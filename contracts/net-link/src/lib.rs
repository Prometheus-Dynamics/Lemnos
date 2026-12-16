//! Generic zero-allocation `#![no_std]` network link contract.
//!
//! [`NetLink`] (and its opt-in `feature = "async"` [`AsyncNetLink`] twin) provides
//! board-agnostic link status snapshots, IPv4 address configuration, traffic counters, and
//! [`McuDeviceRegistry`] metric synchronization without heap allocation, floating-point
//! arithmetic, or 64-bit division. [`EthernetFrames`] (and [`AsyncEthernetFrames`]) moves the
//! frames, so the pieces below run over any link that carries Ethernet: a MAC, a USB network
//! function, a radio. A radio adds [`RadioLink`] (in [`radio`]): joining or starting a network,
//! leaving it, its signal, why it went away, and [`Rejoin`], the failure rule's schedule for
//! joining again.

#![no_std]
#![forbid(unsafe_code)]

pub mod acd;
pub mod acl;
pub mod arp_cache;
pub mod auto_ip;
pub mod dhcpv4_client;
pub mod diagnostics;
pub mod dns_client;
pub mod frame;
pub mod health;
pub mod health_peers;
pub mod icmp;
pub mod icmp_ping;
pub mod igmp;
pub mod lan_discovery;
pub mod lan_stack;
pub mod link_local;
pub mod lldp;
pub mod mdns;
pub mod mdns_peers;
pub mod mdns_query;
pub mod ptp;
pub mod radio;
pub mod responder;
pub mod sntp;
pub mod sntp_client;
pub mod syslog;
pub mod telemetry_udp;
pub mod udp_beacon;
pub mod udp_diag;
pub mod usb_ncm_link;
pub mod wol;

pub use acd::{
    ACD_ANNOUNCE_INTERVAL_MS, ACD_ANNOUNCE_NUM, ACD_ANNOUNCE_WAIT_MS, ACD_DEFEND_INTERVAL_MS,
    ACD_FRAME_LEN, ACD_PROBE_INTERVAL_MS, ACD_PROBE_NUM, ACD_PROBE_WAIT_MS, AcdDefensePolicy,
    AcdMonitor, AcdRxEvent, AcdState, AcdStats, build_acd_announcement_frame,
    build_acd_probe_frame,
};
pub use acl::{
    AclAction, AclDecision, AclProto, AclRule, AclStats, DEFAULT_ACL_MAX_ALLOWED_PORTS,
    DEFAULT_ACL_MAX_RULES, IP_PROTO_TCP, Ipv4Cidr, NetAclFilter, PortAllowEntry,
    TCP_MIN_HEADER_LEN, is_link_local_ipv4, is_loopback_ipv4, is_private_or_link_local, is_rfc1918,
};
pub use arp_cache::{
    ARP_FRAME_LEN, ArpCacheEvent, ArpNeighborCache, ArpNeighborEntry, ArpNeighborIter,
    DEFAULT_ARP_CACHE_MAX_ENTRIES, DEFAULT_ARP_CACHE_TTL_MS, build_arp_request_frame,
};
pub use auto_ip::{
    AUTO_IP_DHCP_RETRY_INTERVAL_MS, AUTO_IP_MIN_DHCP_RETRY_INTERVAL_MS, AutoIpManager, AutoIpMode,
};
pub use dhcpv4_client::{
    DHCPV4_CLIENT_MAX_DISCOVER_ATTEMPTS, DHCPV4_CLIENT_MAX_REQUEST_ATTEMPTS,
    DHCPV4_CLIENT_RETRY_BASE_MS, DHCPV4_CLIENT_RETRY_MAX_MS, Dhcpv4ClientState,
    Dhcpv4ClientStateMachine, Dhcpv4ClientStats, Dhcpv4Lease,
};
pub use diagnostics::{
    METRIC_ARP_NEIGHBORS, METRIC_DISCOVERY_PEERS, METRIC_LINK_FLAPS, METRIC_LINK_HEALTH_PERMILLE,
    NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE, NET_HEALTH_MAX_PERMILLE, NetStackDiagnostics,
};
pub use dns_client::{
    DEFAULT_DNS_CACHE_MAX_ENTRIES, DEFAULT_DNS_CLIENT_PORT, DEFAULT_DNS_TIMEOUT_MS,
    DNS_CACHE_MAX_HOST_LEN, DNS_CACHE_MAX_TTL_SECS, DNS_HEADER_LEN, DNS_MAX_HOSTNAME_LEN,
    DNS_MAX_LABEL_LEN, DNS_MAX_POINTER_JUMPS, DNS_MAX_QUERY_FRAME_LEN, DNS_MAX_QUERY_PACKET_LEN,
    DNS_UDP_PORT, DnsAQueryClient, DnsARecord, DnsCache, DnsCacheEntry, DnsCacheStats,
    DnsClientStats, DnsPendingQuery, build_a_query_frame, build_a_query_frame_with_ports,
    encode_dns_a_query, parse_dns_a_response, skip_dns_name,
};
pub use frame::{
    ETH_IPV4_UDP_HEADER_LEN, ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, IP_PROTO_UDP,
    IPV4_DEFAULT_TTL, IPV4_MIN_HEADER_LEN, Ipv4Header, ParsedUdpFrame, UDP_HEADER_LEN,
    UdpFrameParams, UdpHeader, build_eth_arp_frame, build_eth_ipv4_packet, build_eth_ipv4_udp,
    encode_udp_ipv4, ipv4_udp_checksum, multicast_mac_for_ipv4, parse_eth_ipv4_udp, parse_udp_ipv4,
};
pub use health::{
    LAN_HEALTH_BEACON_LEN, LAN_HEALTH_BEACON_MAGIC, LAN_HEALTH_BEACON_VERSION,
    LAN_HEALTH_FLAG_ACD_CONFLICTED, LAN_HEALTH_FLAG_HAS_ACTIVE_IP, LAN_HEALTH_FLAG_HAS_PTP_DELAY,
    LAN_HEALTH_FLAG_HAS_PTP_OFFSET, LAN_HEALTH_FLAG_LINK_UP, LAN_HEALTH_FLAG_PTP_LOCKED,
    LAN_HEALTH_FLAG_SHUTTING_DOWN, LAN_HEALTH_JSON_MAX_LEN, LAN_SUBSYSTEM_ACD, LAN_SUBSYSTEM_ACL,
    LAN_SUBSYSTEM_ARP, LAN_SUBSYSTEM_AUTO_IP, LAN_SUBSYSTEM_BEACON_RX, LAN_SUBSYSTEM_BEACON_TX,
    LAN_SUBSYSTEM_HEALTH_PEERS, LAN_SUBSYSTEM_ICMP, LAN_SUBSYSTEM_IGMP, LAN_SUBSYSTEM_LLDP_RX,
    LAN_SUBSYSTEM_LLDP_TX, LAN_SUBSYSTEM_MDNS, LAN_SUBSYSTEM_PTP, LAN_SUBSYSTEM_SNTP,
    LAN_SUBSYSTEM_UDP_DIAG, LAN_SUBSYSTEM_WOL, LanHealthBeacon, LanHealthSnapshot,
    LanHealthVerdict, decode_lan_health_beacon, encode_lan_health_beacon, write_lan_health_json,
};
pub use health_peers::{
    DEFAULT_LAN_HEALTH_MAX_PEERS, DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS,
    DEFAULT_LAN_HEALTH_PEER_STALE_MS, LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN,
    LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN, LanHealthFleetSummary, LanHealthPeerEntry,
    LanHealthPeerTable, LanHealthPeerTableStats, LanHealthPeerUpdate, write_lan_health_peers_json,
};
pub use icmp::{
    ICMPV4_HEADER_LEN, ICMPV4_TYPE_ECHO_REPLY, ICMPV4_TYPE_ECHO_REQUEST, IP_PROTO_ICMPV4,
    Icmpv4EchoInfo, handle_icmpv4_echo_request, handle_icmpv4_echo_request_in_place,
    internet_checksum, verify_internet_checksum,
};
pub use icmp_ping::{
    DEFAULT_PING_MAX_INFLIGHT, DEFAULT_PING_PAYLOAD_LEN, DEFAULT_PING_TIMEOUT_US, IcmpPingClient,
    PING_ECHO_FRAME_LEN, PingInflightEntry, PingReply, PingStats,
};
pub use igmp::{
    DEFAULT_IGMP_MAX_GROUPS, DEFAULT_IGMP_UNSOLICITED_DELAY_MS, IGMP_ALL_ROUTERS_GROUP,
    IGMP_ALL_SYSTEMS_GROUP, IGMP_FRAME_LEN, IGMP_IPV4_HEADER_LEN, IGMP_MSG_LEAVE, IGMP_MSG_QUERY,
    IGMP_MSG_V2_REPORT, IGMP_PACKET_LEN, IP_PROTO_IGMP, IPV4_ROUTER_ALERT_OPTION, IgmpRxEvent,
    IgmpStats, IgmpV2Client, IgmpV2Message, build_igmpv2_leave_frame, build_igmpv2_query_frame,
    build_igmpv2_report_frame, is_joinable_multicast_group, parse_igmpv2_frame,
};
pub use lan_discovery::{DiscoveryRxEvent, DiscoveryTxKind, LanDiscoveryService};
pub use lan_stack::{DEFAULT_LAN_STACK_MAX_PEERS, LanServiceStack, LanStackAction};
pub use link_local::{
    ARP_HLEN_ETHERNET, ARP_HTYPE_ETHERNET, ARP_PACKET_LEN, ARP_PLEN_IPV4, ARP_PTYPE_IPV4,
    ArpAction, ArpOpcode, ArpPacket, ETHERTYPE_ARP, LINK_LOCAL_ANNOUNCE_INTERVAL_MS,
    LINK_LOCAL_ANNOUNCE_NUM, LINK_LOCAL_ANNOUNCE_WAIT_MS, LINK_LOCAL_MAX_CONFLICTS,
    LINK_LOCAL_OCTET_0, LINK_LOCAL_OCTET_1, LINK_LOCAL_POOL_SIZE, LINK_LOCAL_PREFIX_LEN,
    LINK_LOCAL_PROBE_MAX_MS, LINK_LOCAL_PROBE_MIN_MS, LINK_LOCAL_PROBE_NUM,
    LINK_LOCAL_PROBE_WAIT_MS, LINK_LOCAL_RATE_LIMIT_INTERVAL_MS, LINK_LOCAL_SUBNET_MASK,
    LinkLocalFallback, LinkLocalState, LinkLocalStateMachine, detect_link_local_conflict,
    handle_arp_for_ipv4, is_ipv4_link_local,
};
pub use lldp::{
    DEFAULT_LLDP_MAX_NEIGHBORS, DEFAULT_LLDP_TTL_SECS, DEFAULT_LLDP_TX_INTERVAL_MS, ETHERTYPE_LLDP,
    LLDP_CHASSIS_SUBTYPE_MAC, LLDP_IANA_ADDR_FAMILY_IPV4, LLDP_IF_NUMBERING_IF_INDEX,
    LLDP_MAX_STR_LEN, LLDP_MIN_FRAME_LEN, LLDP_NEAREST_BRIDGE_MAC, LLDP_PORT_SUBTYPE_IF_NAME,
    LLDP_PORT_SUBTYPE_MAC, LLDP_TLV_CHASSIS_ID, LLDP_TLV_END, LLDP_TLV_MGMT_ADDR,
    LLDP_TLV_PORT_DESC, LLDP_TLV_PORT_ID, LLDP_TLV_SYSTEM_DESC, LLDP_TLV_SYSTEM_NAME, LLDP_TLV_TTL,
    LldpAdvertiser, LldpFrameRef, LldpNeighbor, LldpNeighborEvent, LldpNeighborStats,
    LldpNeighborTable, LldpStats, MIN_LLDP_TX_INTERVAL_MS, build_lldp_frame, parse_lldp_frame,
};
pub use mdns::{
    DNS_CLASS_IN, DNS_TYPE_A, DNS_TYPE_ANY, DNS_TYPE_PTR, DNS_TYPE_SRV, DNS_TYPE_TXT,
    MDNS_ANNOUNCE_BURST_INTERVALS_MS, MDNS_ANNOUNCE_INITIAL_DELAY_MS, MDNS_CLASS_CACHE_FLUSH,
    MDNS_CLASS_IN_FLUSH, MDNS_DEFAULT_REFRESH_INTERVAL_MS, MDNS_DEFAULT_TTL_SECS, MDNS_HEADER_LEN,
    MDNS_MULTICAST_IPV4, MDNS_PORT, MdnsAnnouncePhase, MdnsAnnounceScheduler, MdnsServiceConfig,
    MdnsTxKind, build_mdns_announcement, build_mdns_goodbye, handle_mdns_query,
};
pub use mdns_peers::{
    MDNS_PEER_MAX_HOST_LEN, MDNS_PEER_MAX_TXT_SUMMARY_LEN, MdnsPeer, MdnsPeerCache, MdnsPeerIter,
    PeerCacheEvent,
};
pub use mdns_query::{
    MDNS_CLASS_QU_BIT, MDNS_MAX_KNOWN_ANSWERS, MDNS_QUERY_BASE_INTERVAL_MS,
    MDNS_QUERY_MAX_INTERVAL_MS, MdnsQueryScheduler, build_mdns_ptr_query,
};
pub use ptp::{
    ETHERTYPE_PTP, PTP_DEFAULT_DELAY_REQ_INTERVAL_MS, PTP_DEFAULT_DOMAIN, PTP_DEFAULT_FILTER_SHIFT,
    PTP_DEFAULT_SYNC_TIMEOUT_MS, PTP_DELAY_REQ_MSG_LEN, PTP_DELAY_RESP_MSG_LEN, PTP_FLAG_TWO_STEP,
    PTP_FOLLOW_UP_MSG_LEN, PTP_HEADER_LEN, PTP_IPV4_MULTICAST_IP, PTP_IPV4_MULTICAST_MAC,
    PTP_L2_DELAY_RESP_FRAME_LEN, PTP_L2_EVENT_FRAME_LEN, PTP_L2_MIN_FRAME_LEN,
    PTP_L2_MULTICAST_MAC, PTP_L2_PDELAY_MULTICAST_MAC, PTP_NS_PER_SEC, PTP_SYNC_MSG_LEN,
    PTP_UDP_DELAY_RESP_FRAME_LEN, PTP_UDP_EVENT_FRAME_LEN, PTP_UDP_EVENT_PORT,
    PTP_UDP_GENERAL_PORT, PTP_VERSION_2, ParsedPtpFrame, PtpClockSample, PtpHeader, PtpMessage,
    PtpMessageType, PtpPortIdentity, PtpRxEvent, PtpStats, PtpTimestamp, PtpTransport, PtpV2Client,
    build_ptp_l2_frame, build_ptp_udp_frame, encode_ptp_message, parse_ptp_ethernet_frame,
    parse_ptp_message,
};
#[cfg(feature = "async")]
pub use radio::AsyncRadioLink;
pub use radio::{
    JoinRequest, LeaveReason, MAX_PASSPHRASE, MAX_SSID, REJOIN_CAP_MS, REJOIN_FIRST_MS, RadioLink,
    RadioRole, RadioState, RadioStatus, Rejoin, Security, Ssid,
};
pub use responder::{ResponderAction, ResponderStats, StaticLinkResponder};
pub use sntp::{
    NTP_UNIX_EPOCH_OFFSET_SECS, NTP_VERSION_4, NtpMode, NtpTimestamp, SNTP_PACKET_LEN, SNTP_PORT,
    SntpPacket, SntpSample, handle_sntp_client_request, parse_sntp_server_reply,
};
pub use sntp_client::{
    DEFAULT_SNTP_CLIENT_PORT, DEFAULT_SNTP_TIMEOUT_US, SNTP_FRAME_LEN, SNTP_MAX_STRATUM,
    SNTP_MIN_STRATUM, SntpClientStats, SntpClockClient, SntpClockSample, SntpPendingRequest,
};
pub use syslog::{
    DEFAULT_SYSLOG_BURST, DEFAULT_SYSLOG_REFILL_INTERVAL_MS, DEFAULT_SYSLOG_SRC_PORT,
    SYSLOG_MAX_APP_NAME_LEN, SYSLOG_MAX_FRAME_LEN, SYSLOG_MAX_HOSTNAME_LEN, SYSLOG_MAX_PAYLOAD_LEN,
    SYSLOG_UDP_PORT, SyslogEmitterStats, SyslogFacility, SyslogFormat, SyslogRateLimiter,
    SyslogSeverity, UdpSyslogEmitter, build_syslog_frame, build_syslog_frame_with_format,
    encode_syslog_payload,
};
pub use telemetry_udp::{
    DEFAULT_TELEMETRY_BURST, DEFAULT_TELEMETRY_REFILL_INTERVAL_MS,
    DEFAULT_TELEMETRY_RX_MAX_STREAMS, TELEMETRY_SEQ_HEADER_LEN, TELEMETRY_SEQ_MAGIC,
    TELEMETRY_SEQ_MAX_BODY_LEN, TELEMETRY_SEQ_VERSION, TELEMETRY_UDP_MAX_FRAME_LEN,
    TELEMETRY_UDP_MAX_PAYLOAD_LEN, TelemetryRateLimiter, TelemetryRxPacket, TelemetryRxStats,
    TelemetrySeqOrder, TelemetryStreamState, UdpTelemetryEmitter, UdpTelemetryHeader,
    UdpTelemetryReceiver, UdpTelemetrySeq, UdpTelemetryStats, build_udp_datagram_frame,
    build_udp_datagram_frame_with_id, crc32c, crc32c_update,
};
pub use udp_beacon::{
    BeaconRxStats, BeaconTarget, BeaconTxStats, DEFAULT_BEACON_INTERVAL_MS,
    DEFAULT_BEACON_MAX_PAYLOAD, DEFAULT_BEACON_TTL, IPV4_MULTICAST_MAC_PREFIX, ReceivedBeacon,
    UdpBroadcastBeacon, UdpBroadcastBeaconRx, build_udp_beacon_frame, ipv4_multicast_mac,
    is_ipv4_multicast, parse_udp_beacon_frame, subnet_broadcast_ipv4,
};
pub use udp_diag::{
    AcdStateCode, DEFAULT_UDP_DIAG_PORT, DhcpClientStateCode, LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED,
    LAN_ARP_SUMMARY_FLAG_HAS_LATEST, LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS, LAN_ARP_SUMMARY_MAGIC,
    LAN_ARP_SUMMARY_VERSION, LAN_ARP_SUMMARY_WIRE_LEN, LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER,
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
    LAN_FULL_SUMMARY_VERSION, LAN_FULL_SUMMARY_WIRE_LEN, LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED,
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
    LAN_STACK_COUNTERS_VERSION, LAN_STACK_COUNTERS_WIRE_LEN, LAN_TIME_SYNC_FLAG_PTP_ENABLED,
    LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE, LAN_TIME_SYNC_FLAG_PTP_LOCKED,
    LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP, LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED,
    LAN_TIME_SYNC_FLAG_SNTP_SYNCED, LAN_TIME_SYNC_SUMMARY_MAGIC, LAN_TIME_SYNC_SUMMARY_VERSION,
    LAN_TIME_SYNC_SUMMARY_WIRE_LEN, LanArpSummarySnapshot, LanBeaconSummarySnapshot,
    LanDhcpSummarySnapshot, LanFleetPeersWire, LanFullSummarySnapshot, LanIgmpSummarySnapshot,
    LanIpModeCode, LanLldpSummarySnapshot, LanMdnsSummarySnapshot, LanSecuSummarySnapshot,
    LanStackCountersSnapshot, LanTimeSyncSummarySnapshot, PtpSyncState,
    UDP_DIAG_ARPS_REPLY_FRAME_LEN, UDP_DIAG_BEAC_REPLY_FRAME_LEN, UDP_DIAG_CMD_ARPS,
    UDP_DIAG_CMD_BEAC, UDP_DIAG_CMD_DHCP, UDP_DIAG_CMD_HEALTH, UDP_DIAG_CMD_IGMP,
    UDP_DIAG_CMD_LLDP, UDP_DIAG_CMD_MDNS, UDP_DIAG_CMD_PEER, UDP_DIAG_CMD_PING, UDP_DIAG_CMD_SECU,
    UDP_DIAG_CMD_STAT, UDP_DIAG_CMD_SUMM, UDP_DIAG_CMD_TIME, UDP_DIAG_DHCP_REPLY_FRAME_LEN,
    UDP_DIAG_HEALTH_REPLY_FRAME_LEN, UDP_DIAG_IGMP_REPLY_FRAME_LEN, UDP_DIAG_LLDP_REPLY_FRAME_LEN,
    UDP_DIAG_MDNS_REPLY_FRAME_LEN, UDP_DIAG_PEER_REPLY_FRAME_LEN, UDP_DIAG_PING_REPLY_FRAME_LEN,
    UDP_DIAG_REPLY_PONG, UDP_DIAG_SECU_REPLY_FRAME_LEN, UDP_DIAG_STAT_REPLY_FRAME_LEN,
    UDP_DIAG_SUMM_REPLY_FRAME_LEN, UDP_DIAG_TIME_REPLY_FRAME_LEN, UdpDiagContext, UdpDiagResponder,
    UdpDiagRxEvent, UdpDiagStats, decode_lan_arp_summary, decode_lan_beacon_summary,
    decode_lan_dhcp_summary, decode_lan_fleet_peers, decode_lan_full_summary,
    decode_lan_igmp_summary, decode_lan_lldp_summary, decode_lan_mdns_summary,
    decode_lan_secu_summary, decode_lan_stack_counters, decode_lan_time_sync_summary,
    encode_lan_arp_summary, encode_lan_beacon_summary, encode_lan_dhcp_summary,
    encode_lan_fleet_peers, encode_lan_full_summary, encode_lan_igmp_summary,
    encode_lan_lldp_summary, encode_lan_mdns_summary, encode_lan_secu_summary,
    encode_lan_stack_counters, encode_lan_time_sync_summary,
};
pub use usb_ncm_link::{HostLeaseState, UsbNcmAutoLink};
pub use wol::{
    ETHERTYPE_WOL, WOL_ALT_UDP_PORT, WOL_L2_FRAME_LEN, WOL_L2_MAX_FRAME_LEN, WOL_MAC_REPETITIONS,
    WOL_MAGIC_LEN, WOL_SECUREON_LEN_4, WOL_SECUREON_LEN_6, WOL_SYNC_LEN, WOL_UDP_FRAME_LEN,
    WOL_UDP_MAX_FRAME_LEN, WOL_UDP_PORT, WolDetector, WolMagicPacket, WolPassword, WolStats,
    WolTransport, build_wol_l2_frame, build_wol_magic_payload, build_wol_udp_frame,
    parse_wol_magic_packet, parse_wol_magic_packet_with_port, parse_wol_magic_payload,
};

use lemnos_contract_mcu_registry::{DeviceEntry, DeviceHealth, McuDeviceRegistry, MetricKey};
pub use lemnos_core::{Result, Status};

/// Physical or logical transport backing a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkTransport {
    /// Reduced Media-Independent Interface Ethernet MAC/PHY link.
    EthernetRmii,
    /// USB Communications Device Class Network Control Model link.
    UsbCdcNcm,
    /// Wi-Fi station (client) interface.
    WifiSta,
    /// Wi-Fi access point interface.
    WifiAp,
    /// Framed IP tunnel carried over a USB UART bridge.
    UsbUartTunnel,
}

impl LinkTransport {
    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EthernetRmii => "ethernet_rmii",
            Self::UsbCdcNcm => "usb_cdc_ncm",
            Self::WifiSta => "wifi_sta",
            Self::WifiAp => "wifi_ap",
            Self::UsbUartTunnel => "usb_uart_tunnel",
        }
    }
}

/// Operational carrier state of a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LinkState {
    /// Carrier is absent or the link is administratively down.
    #[default]
    Down,
    /// Link is performing auto-negotiation, association, or address acquisition.
    Negotiating,
    /// Link is up and ready to pass traffic.
    Up,
}

impl LinkState {
    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Negotiating => "negotiating",
            Self::Up => "up",
        }
    }

    /// Returns `true` when the link is in [`LinkState::Up`].
    pub const fn is_up(self) -> bool {
        matches!(self, Self::Up)
    }
}

/// Four-octet IPv4 address in network byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    /// Unspecified address (`0.0.0.0`).
    pub const UNSPECIFIED: Self = Self([0, 0, 0, 0]);

    /// Loopback address (`127.0.0.1`).
    pub const LOOPBACK: Self = Self([127, 0, 0, 1]);

    /// Limited broadcast address (`255.255.255.255`).
    pub const BROADCAST: Self = Self([255, 255, 255, 255]);

    /// Constructs an IPv4 address from four octets (`a.b.c.d`).
    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }

    /// Returns the four octets in network byte order.
    pub const fn octets(self) -> [u8; 4] {
        self.0
    }

    /// Returns `true` when all four octets are zero (`0.0.0.0`).
    pub const fn is_unspecified(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    /// Packs the address into a big-endian `u32`.
    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    /// Unpacks a big-endian `u32` into an IPv4 address.
    pub const fn from_u32(v: u32) -> Self {
        Self(v.to_be_bytes())
    }

    /// Converts a CIDR prefix length (`0..=32`) into an IPv4 subnet mask.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `prefix_len > 32`.
    pub const fn netmask_from_prefix(prefix_len: u8) -> Result<Self> {
        if prefix_len > 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mask = if prefix_len == 0 {
            0
        } else {
            u32::MAX << (32 - prefix_len)
        };
        Ok(Self::from_u32(mask))
    }
}

/// IPv4 address provisioning configuration for a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Ipv4Config {
    /// Acquire IPv4 address, prefix length, gateway, and DNS via DHCP.
    #[default]
    Dhcp,
    /// Configure a static IPv4 address and prefix length with optional gateway and DNS server.
    Static {
        /// Assigned unicast IPv4 address (must not be `0.0.0.0`).
        addr: Ipv4Addr,
        /// Subnet prefix length in bits (`0..=32`).
        prefix_len: u8,
        /// Optional default gateway IPv4 address.
        gateway: Option<Ipv4Addr>,
        /// Optional DNS resolver IPv4 address.
        dns: Option<Ipv4Addr>,
    },
}

impl Ipv4Config {
    /// Validates the IPv4 configuration.
    ///
    /// Rejects [`Ipv4Config::Static`] entries whose `prefix_len > 32` or whose `addr` is
    /// [`Ipv4Addr::UNSPECIFIED`] with `Err(Status::INVALID_ARGUMENT)`.
    pub const fn validate(self) -> Result<Self> {
        match self {
            Self::Dhcp => Ok(self),
            Self::Static {
                addr, prefix_len, ..
            } => {
                if prefix_len > 32 || addr.is_unspecified() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                Ok(self)
            }
        }
    }
}

/// Saturating transmit and receive traffic counters for a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NetLinkCounters {
    /// Total transmitted bytes.
    pub tx_bytes: u64,
    /// Total received bytes.
    pub rx_bytes: u64,
    /// Total transmitted frames.
    pub tx_frames: u32,
    /// Total received frames.
    pub rx_frames: u32,
    /// Total transmit errors.
    pub tx_errors: u32,
    /// Total receive errors.
    pub rx_errors: u32,
}

impl NetLinkCounters {
    /// Returns a zeroed counter block usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            tx_bytes: 0,
            rx_bytes: 0,
            tx_frames: 0,
            rx_frames: 0,
            tx_errors: 0,
            rx_errors: 0,
        }
    }

    /// Records one transmitted frame of `bytes` octets using saturating arithmetic.
    pub fn record_tx(&mut self, bytes: u32) {
        self.tx_bytes = self.tx_bytes.saturating_add(u64::from(bytes));
        self.tx_frames = self.tx_frames.saturating_add(1);
    }

    /// Records one received frame of `bytes` octets using saturating arithmetic.
    pub fn record_rx(&mut self, bytes: u32) {
        self.rx_bytes = self.rx_bytes.saturating_add(u64::from(bytes));
        self.rx_frames = self.rx_frames.saturating_add(1);
    }

    /// Increments the transmit error counter using saturating arithmetic.
    pub fn record_tx_error(&mut self) {
        self.tx_errors = self.tx_errors.saturating_add(1);
    }

    /// Increments the receive error counter using saturating arithmetic.
    pub fn record_rx_error(&mut self) {
        self.rx_errors = self.rx_errors.saturating_add(1);
    }

    /// Returns `tx_errors + rx_errors` using saturating arithmetic.
    pub const fn total_errors(self) -> u32 {
        self.tx_errors.saturating_add(self.rx_errors)
    }
}

/// Point-in-time snapshot of a network link's state, addressing, and counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetLinkSnapshot {
    /// Stable resource identifier matching the device registry ID (for example `"eth0"`).
    pub id: &'static str,
    /// Underlying link transport type.
    pub transport: LinkTransport,
    /// Current carrier state.
    pub state: LinkState,
    /// Hardware MAC address when the transport has one.
    pub mac: Option<[u8; 6]>,
    /// Active link speed in megabits per second (`0` when down or unknown).
    pub speed_mbps: u16,
    /// `true` when operating in full-duplex mode.
    pub full_duplex: bool,
    /// Active IPv4 address when assigned.
    pub ipv4: Option<Ipv4Addr>,
    /// Active IPv4 subnet prefix length (`0..=32`).
    pub prefix_len: u8,
    /// Active IPv4 default gateway when assigned.
    pub gateway: Option<Ipv4Addr>,
    /// Configured IPv4 provisioning mode.
    pub config: Ipv4Config,
    /// Cumulative traffic and error counters.
    pub counters: NetLinkCounters,
}

impl NetLinkSnapshot {
    /// Creates an initial down-state snapshot with DHCP configuration and zeroed counters.
    pub const fn new(id: &'static str, transport: LinkTransport) -> Self {
        Self {
            id,
            transport,
            state: LinkState::Down,
            mac: None,
            speed_mbps: 0,
            full_duplex: false,
            ipv4: None,
            prefix_len: 0,
            gateway: None,
            config: Ipv4Config::Dhcp,
            counters: NetLinkCounters::zero(),
        }
    }

    /// Writes link health and standard metrics into `entry`.
    ///
    /// Maps [`LinkState::Up`] to [`DeviceHealth::Healthy`], [`LinkState::Negotiating`] to
    /// [`DeviceHealth::Degraded`], and [`LinkState::Down`] to [`DeviceHealth::Offline`], then
    /// updates [`MetricKey::LinkUp`], [`MetricKey::LinkSpeedMbps`],
    /// [`MetricKey::LinkFullDuplex`], and [`MetricKey::ErrorCount`] (clamping
    /// [`NetLinkCounters::total_errors`] to `i32::MAX`).
    pub fn sync_to_entry(&self, entry: &mut DeviceEntry) -> Result<()> {
        let health = match self.state {
            LinkState::Up => DeviceHealth::Healthy,
            LinkState::Negotiating => DeviceHealth::Degraded,
            LinkState::Down => DeviceHealth::Offline,
        };
        entry.set_health(health);
        entry.set_metric(MetricKey::LinkUp, i32::from(self.state.is_up()))?;
        entry.set_metric(MetricKey::LinkSpeedMbps, i32::from(self.speed_mbps))?;
        entry.set_metric(MetricKey::LinkFullDuplex, i32::from(self.full_duplex))?;
        let errors = self.counters.total_errors().min(i32::MAX as u32) as i32;
        entry.set_metric(MetricKey::ErrorCount, errors)?;
        Ok(())
    }

    /// Looks up `self.id` in `reg` and synchronizes health and link metrics into that entry.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when no device with `self.id` is registered.
    pub fn sync_to_registry<const N: usize>(&self, reg: &mut McuDeviceRegistry<N>) -> Result<()> {
        let entry = reg.get_mut(self.id).ok_or(Status::NOT_FOUND)?;
        self.sync_to_entry(entry)
    }
}

/// Saturating link-flap, uptime, and traffic counter telemetry for a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LinkFlapStats {
    /// Number of carrier down-to-up transitions recorded.
    pub up_transitions: u32,
    /// Number of carrier up-to-down transitions recorded.
    pub down_transitions: u32,
    /// Current carrier state (`true` when up).
    pub link_up: bool,
    /// Monotonic timestamp in milliseconds of the most recent carrier transition or reset.
    pub last_change_ms: u64,
    /// Accumulated uptime in milliseconds across completed up intervals.
    pub total_uptime_ms: u64,
    /// Cumulative traffic and error counters associated with the link.
    pub counters: NetLinkCounters,
}

impl LinkFlapStats {
    /// Creates zeroed flap and uptime statistics starting in the link-down state.
    pub const fn new() -> Self {
        Self {
            up_transitions: 0,
            down_transitions: 0,
            link_up: false,
            last_change_ms: 0,
            total_uptime_ms: 0,
            counters: NetLinkCounters::zero(),
        }
    }

    /// Records a carrier state observation at monotonic timestamp `now_ms`.
    ///
    /// Duplicate observations matching [`Self::link_up`] are ignored. A down-to-up transition
    /// increments [`Self::up_transitions`] and updates [`Self::last_change_ms`]; an up-to-down
    /// transition adds `now_ms.saturating_sub(self.last_change_ms)` into
    /// [`Self::total_uptime_ms`], increments [`Self::down_transitions`], and updates
    /// [`Self::last_change_ms`].
    pub fn record_state(&mut self, up: bool, now_ms: u64) {
        if self.link_up == up {
            return;
        }
        if up {
            self.up_transitions = self.up_transitions.saturating_add(1);
            self.link_up = true;
            self.last_change_ms = now_ms;
        } else {
            self.total_uptime_ms = self
                .total_uptime_ms
                .saturating_add(now_ms.saturating_sub(self.last_change_ms));
            self.down_transitions = self.down_transitions.saturating_add(1);
            self.link_up = false;
            self.last_change_ms = now_ms;
        }
    }

    /// Returns total accumulated uptime in milliseconds, including elapsed time in the current up
    /// interval when [`Self::link_up`] is `true`.
    pub const fn total_uptime_ms(&self, now_ms: u64) -> u64 {
        if self.link_up {
            self.total_uptime_ms
                .saturating_add(now_ms.saturating_sub(self.last_change_ms))
        } else {
            self.total_uptime_ms
        }
    }

    /// Returns elapsed uptime in milliseconds for the current up interval, or `0` when down.
    pub const fn current_uptime_ms(&self, now_ms: u64) -> u64 {
        if self.link_up {
            now_ms.saturating_sub(self.last_change_ms)
        } else {
            0
        }
    }

    /// Returns `up_transitions + down_transitions` using saturating arithmetic.
    pub const fn flap_count(&self) -> u32 {
        self.up_transitions.saturating_add(self.down_transitions)
    }

    /// Records one transmitted frame of `bytes` octets into [`Self::counters`].
    pub fn record_tx(&mut self, bytes: u32) {
        self.counters.record_tx(bytes);
    }

    /// Records one received frame of `bytes` octets into [`Self::counters`].
    pub fn record_rx(&mut self, bytes: u32) {
        self.counters.record_rx(bytes);
    }

    /// Increments the transmit error counter in [`Self::counters`].
    pub fn record_tx_error(&mut self) {
        self.counters.record_tx_error();
    }

    /// Increments the receive error counter in [`Self::counters`].
    pub fn record_rx_error(&mut self) {
        self.counters.record_rx_error();
    }

    /// Copies traffic and error counters from `snapshot` into [`Self::counters`].
    pub fn sync_counters_from_snapshot(&mut self, snapshot: &NetLinkSnapshot) {
        self.counters = snapshot.counters;
    }

    /// Writes [`Self::counters`] into `snapshot.counters`.
    pub fn apply_counters_to_snapshot(&self, snapshot: &mut NetLinkSnapshot) {
        snapshot.counters = self.counters;
    }

    /// Resets transition counts, accumulated uptime, and traffic counters at `now_ms` while
    /// preserving the current [`Self::link_up`] state and setting `last_change_ms = now_ms`.
    pub fn reset(&mut self, now_ms: u64) {
        self.up_transitions = 0;
        self.down_transitions = 0;
        self.last_change_ms = now_ms;
        self.total_uptime_ms = 0;
        self.counters = NetLinkCounters::zero();
    }
}

const fn hex_nibble(n: u8) -> u8 {
    let v = n & 0x0F;
    if v < 10 { b'0' + v } else { b'a' + (v - 10) }
}

/// Six-octet IEEE 802 MAC address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    /// All-zero MAC address (`00:00:00:00:00:00`).
    pub const ZERO: Self = Self([0; 6]);

    /// Broadcast MAC address (`ff:ff:ff:ff:ff:ff`).
    pub const BROADCAST: Self = Self([0xFF; 6]);

    /// Constructs a MAC address from six octets.
    pub const fn new(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    /// Returns the six octets of the MAC address.
    pub const fn octets(self) -> [u8; 6] {
        self.0
    }

    /// Returns `true` when the address is unicast (I/G bit is clear).
    pub const fn is_unicast(self) -> bool {
        (self.0[0] & 0x01) == 0
    }

    /// Returns `true` when the address is multicast (I/G bit is set).
    pub const fn is_multicast(self) -> bool {
        (self.0[0] & 0x01) != 0
    }

    /// Returns `true` when the address is locally administered (U/L bit is set).
    pub const fn is_locally_administered(self) -> bool {
        (self.0[0] & 0x02) != 0
    }

    /// Returns the unicast, locally administered form of this MAC address.
    pub const fn to_locally_administered(self) -> Self {
        Self([
            (self.0[0] | 0x02) & !0x01,
            self.0[1],
            self.0[2],
            self.0[3],
            self.0[4],
            self.0[5],
        ])
    }

    /// Formats the MAC address as lowercase colon-separated hex (`aa:bb:cc:dd:ee:ff`).
    pub fn format_hex(self, out: &mut [u8; 17]) -> &str {
        for (i, b) in self.0.into_iter().enumerate() {
            let base = i * 3;
            out[base] = hex_nibble(b >> 4);
            out[base + 1] = hex_nibble(b & 0x0F);
            if i < 5 {
                out[base + 2] = b':';
            }
        }
        core::str::from_utf8(out).unwrap_or("")
    }
}

/// Default hostname prefix for deterministic USB CDC-NCM node names.
pub const DEFAULT_HOSTNAME_PREFIX: &str = "node";

/// First IPv4 octet of the USB CDC-NCM point-to-point subnet pool (`10.42.<subnet>.0/30`).
pub const USB_NCM_SUBNET_OCTET_0: u8 = 10;

/// Second IPv4 octet of the USB CDC-NCM point-to-point subnet pool (`10.42.<subnet>.0/30`).
pub const USB_NCM_SUBNET_OCTET_1: u8 = 42;

/// CIDR prefix length for point-to-point USB CDC-NCM links (`/30`).
pub const USB_NCM_PREFIX_LEN: u8 = 30;

/// Deterministic multi-board USB CDC-NCM and point-to-point IPv4 link identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct UsbNcmIdentity {
    /// Locally administered unicast MAC address assigned to the device endpoint.
    pub device_mac: MacAddr,
    /// Locally administered unicast MAC address assigned to the host endpoint.
    pub host_mac: MacAddr,
    /// Point-to-point IPv4 address assigned to the device (`10.42.<subnet>.1`).
    pub device_ip: Ipv4Addr,
    /// Point-to-point IPv4 address assigned to the host (`10.42.<subnet>.2`).
    pub host_ip: Ipv4Addr,
    /// CIDR prefix length for the point-to-point link (`/30`).
    pub prefix_len: u8,
    /// Third IPv4 octet (`1..=254`) derived from the hardware MAC address.
    pub subnet_octet: u8,
    /// Six lowercase ASCII hex digits representing the trailing three hardware MAC bytes.
    pub suffix_hex: [u8; 6],
}

impl UsbNcmIdentity {
    /// Derives a deterministic USB CDC-NCM identity from a 6-byte hardware eFuse MAC address.
    pub const fn from_efuse_mac(efuse_mac: [u8; 6]) -> Self {
        let device_mac = MacAddr::new(efuse_mac).to_locally_administered();
        let d = device_mac.octets();
        let host_mac = MacAddr::new([d[0] ^ 0x04, d[1], d[2], d[3], d[4], d[5] ^ 0x01]);

        let mut h: u32 = 0x811C_9DC5;
        let mut i = 0;
        while i < 6 {
            h ^= efuse_mac[i] as u32;
            h = h.wrapping_mul(0x0100_0193);
            i += 1;
        }
        let mixed = h ^ (h >> 16);
        let subnet_octet = ((mixed % 254) as u8) + 1;

        let device_ip = Ipv4Addr::new(
            USB_NCM_SUBNET_OCTET_0,
            USB_NCM_SUBNET_OCTET_1,
            subnet_octet,
            1,
        );
        let host_ip = Ipv4Addr::new(
            USB_NCM_SUBNET_OCTET_0,
            USB_NCM_SUBNET_OCTET_1,
            subnet_octet,
            2,
        );
        let suffix_hex = [
            hex_nibble(efuse_mac[3] >> 4),
            hex_nibble(efuse_mac[3] & 0x0F),
            hex_nibble(efuse_mac[4] >> 4),
            hex_nibble(efuse_mac[4] & 0x0F),
            hex_nibble(efuse_mac[5] >> 4),
            hex_nibble(efuse_mac[5] & 0x0F),
        ];

        Self {
            device_mac,
            host_mac,
            device_ip,
            host_ip,
            prefix_len: USB_NCM_PREFIX_LEN,
            subnet_octet,
            suffix_hex,
        }
    }

    /// Returns the static IPv4 configuration for the device endpoint.
    pub const fn device_ipv4_config(self) -> Ipv4Config {
        Ipv4Config::Static {
            addr: self.device_ip,
            prefix_len: self.prefix_len,
            gateway: None,
            dns: None,
        }
    }

    /// Returns the 6-character lowercase hex suffix as a string slice.
    pub fn suffix_str(&self) -> &str {
        core::str::from_utf8(&self.suffix_hex).unwrap_or("")
    }

    /// Formats `<prefix>-<suffix>` into `out` without allocating.
    ///
    /// Rejects empty prefixes or prefixes longer than 56 bytes with
    /// `Err(Status::INVALID_ARGUMENT)`, and buffers smaller than `prefix.len() + 7` with
    /// `Err(Status::BUFFER_TOO_SMALL)`.
    pub fn format_hostname<'a>(&self, prefix: &str, out: &'a mut [u8]) -> Result<&'a str> {
        if prefix.is_empty() || prefix.len() > 56 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let prefix_bytes = prefix.as_bytes();
        let needed = prefix_bytes.len() + 7;
        if out.len() < needed {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        out[..prefix_bytes.len()].copy_from_slice(prefix_bytes);
        out[prefix_bytes.len()] = b'-';
        out[prefix_bytes.len() + 1..needed].copy_from_slice(&self.suffix_hex);
        core::str::from_utf8(&out[..needed]).map_err(|_| Status::INVALID_ARGUMENT)
    }

    /// Builds a [`NetLinkSnapshot`] for this USB CDC-NCM identity.
    pub const fn to_snapshot(self, id: &'static str, state: LinkState) -> NetLinkSnapshot {
        NetLinkSnapshot {
            id,
            transport: LinkTransport::UsbCdcNcm,
            state,
            mac: Some(self.device_mac.octets()),
            speed_mbps: 0,
            full_duplex: false,
            ipv4: Some(self.device_ip),
            prefix_len: self.prefix_len,
            gateway: None,
            config: self.device_ipv4_config(),
            counters: NetLinkCounters::zero(),
        }
    }
}

/// UDP destination port for DHCPv4 server messages (RFC 2131).
pub const DHCPV4_SERVER_PORT: u16 = 67;

/// UDP destination port for DHCPv4 client messages (RFC 2131).
pub const DHCPV4_CLIENT_PORT: u16 = 68;

/// Fixed DHCPv4 header length in bytes (236-byte BOOTP header plus 4-byte magic cookie).
pub const DHCPV4_HEADER_LEN: usize = 240;

/// Minimum DHCPv4 reply packet length in bytes.
pub const DHCPV4_MIN_REPLY_LEN: usize = 300;

/// DHCPv4 options magic cookie (`99.130.83.99`, RFC 2131).
pub const DHCPV4_MAGIC_COOKIE: [u8; 4] = [0x63, 0x82, 0x53, 0x63];

/// Default DHCPv4 address lease duration in seconds (1 hour).
pub const DEFAULT_DHCPV4_LEASE_SECS: u32 = 3600;

/// DHCPv4 message type carried in option 53 (RFC 2132).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Dhcpv4MessageType {
    /// Client broadcast to locate available servers (`DHCPDISCOVER`).
    Discover = 1,
    /// Server response offering an IPv4 lease (`DHCPOFFER`).
    Offer = 2,
    /// Client request for offered or existing parameters (`DHCPREQUEST`).
    Request = 3,
    /// Client notice that the offered address is already in use (`DHCPDECLINE`).
    Decline = 4,
    /// Server confirmation with committed parameters (`DHCPACK`).
    Ack = 5,
    /// Server refusal of a client's address request (`DHCPNAK`).
    Nak = 6,
    /// Client release of an active lease (`DHCPRELEASE`).
    Release = 7,
    /// Client request for local configuration parameters only (`DHCPINFORM`).
    Inform = 8,
}

impl Dhcpv4MessageType {
    /// Decodes a raw option 53 message type octet.
    pub const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Discover),
            2 => Some(Self::Offer),
            3 => Some(Self::Request),
            4 => Some(Self::Decline),
            5 => Some(Self::Ack),
            6 => Some(Self::Nak),
            7 => Some(Self::Release),
            8 => Some(Self::Inform),
            _ => None,
        }
    }
}

/// Static lease parameters offered by the minimal single-client DHCPv4 responder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dhcpv4OfferConfig {
    /// IPv4 address of the responding DHCPv4 server (option 54 and `siaddr`).
    pub server_ip: Ipv4Addr,
    /// IPv4 address offered to the client (`yiaddr`).
    pub offered_ip: Ipv4Addr,
    /// IPv4 subnet mask advertised in option 1.
    pub subnet_mask: Ipv4Addr,
    /// Optional default router IPv4 address advertised in option 3.
    pub router: Option<Ipv4Addr>,
    /// Optional DNS resolver IPv4 address advertised in option 6.
    pub dns: Option<Ipv4Addr>,
    /// Lease duration in seconds advertised in option 51.
    pub lease_secs: u32,
}

impl Dhcpv4OfferConfig {
    /// Constructs a DHCPv4 offer configuration without a DNS option.
    pub const fn new(
        server_ip: Ipv4Addr,
        offered_ip: Ipv4Addr,
        subnet_mask: Ipv4Addr,
        router: Option<Ipv4Addr>,
        lease_secs: u32,
    ) -> Self {
        Self {
            server_ip,
            offered_ip,
            subnet_mask,
            router,
            dns: None,
            lease_secs,
        }
    }

    /// Sets the optional DNS resolver IPv4 address advertised in option 6.
    pub const fn with_dns(mut self, dns: Ipv4Addr) -> Self {
        self.dns = Some(dns);
        self
    }

    /// Builds a point-to-point DHCPv4 offer configuration from a [`UsbNcmIdentity`].
    pub const fn from_usb_ncm(id: &UsbNcmIdentity) -> Self {
        let subnet_mask = match Ipv4Addr::netmask_from_prefix(id.prefix_len) {
            Ok(mask) => mask,
            Err(_) => Ipv4Addr::new(255, 255, 255, 252),
        };
        Self {
            server_ip: id.device_ip,
            offered_ip: id.host_ip,
            subnet_mask,
            router: Some(id.device_ip),
            dns: None,
            lease_secs: DEFAULT_DHCPV4_LEASE_SECS,
        }
    }

    /// Builds a `/24` DHCPv4 offer configuration from a [`UsbNcmIdentity`].
    pub const fn from_usb_ncm_slash24(id: &UsbNcmIdentity) -> Self {
        Self {
            server_ip: id.device_ip,
            offered_ip: id.host_ip,
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(id.device_ip),
            dns: None,
            lease_secs: DEFAULT_DHCPV4_LEASE_SECS,
        }
    }

    /// Validates that server, offered, and mask addresses are specified, distinct, and leased.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when any required address is `0.0.0.0`,
    /// `server_ip == offered_ip`, or `lease_secs == 0`.
    pub const fn validate(self) -> Result<Self> {
        if self.server_ip.is_unspecified()
            || self.offered_ip.is_unspecified()
            || self.subnet_mask.is_unspecified()
            || self.server_ip.to_u32() == self.offered_ip.to_u32()
            || self.lease_secs == 0
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(self)
    }
}

/// Parsed metadata describing a generated DHCPv4 reply packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Dhcpv4ReplyInfo {
    /// Incoming client DHCPv4 message type.
    pub request_type: Dhcpv4MessageType,
    /// Outgoing server DHCPv4 message type.
    pub reply_type: Dhcpv4MessageType,
    /// Transaction identifier echoed from the client request.
    pub xid: u32,
    /// Client Ethernet MAC address extracted from `chaddr`.
    pub client_mac: MacAddr,
    /// `true` when the client set the BOOTP broadcast flag (`0x8000`).
    pub broadcast: bool,
    /// Number of valid bytes written to the reply buffer.
    pub reply_len: usize,
}

/// Parses an untrusted RFC 2131 DHCPv4 client packet and encodes a reply without allocating.
///
/// Responds to `DHCPDISCOVER` with `DHCPOFFER`, and to `DHCPREQUEST` with `DHCPACK` or
/// `DHCPNAK` (when the client requests a different IPv4 address). Returns
/// `Err(Status::NOT_FOUND)` when a `DHCPREQUEST` targets another server identifier,
/// `Err(Status::NOT_SUPPORTED)` for unhandled message types, and
/// `Err(Status::INVALID_ARGUMENT)` for invalid configurations or malformed packets.
pub fn handle_dhcpv4_request(
    config: &Dhcpv4OfferConfig,
    request: &[u8],
    reply_buf: &mut [u8; DHCPV4_MIN_REPLY_LEN],
) -> Result<Dhcpv4ReplyInfo> {
    let config = config.validate()?;

    if request.len() < DHCPV4_HEADER_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if request[0] != 1 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if request[1] != 1 || request[2] != 6 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if request[236..240] != DHCPV4_MAGIC_COOKIE {
        return Err(Status::INVALID_ARGUMENT);
    }

    let xid = u32::from_be_bytes([request[4], request[5], request[6], request[7]]);
    let flags = [request[10], request[11]];
    let broadcast = (flags[0] & 0x80) != 0;
    let client_mac = MacAddr::new([
        request[28],
        request[29],
        request[30],
        request[31],
        request[32],
        request[33],
    ]);

    let mut msg_type: Option<Dhcpv4MessageType> = None;
    let mut req_server_id: Option<Ipv4Addr> = None;
    let mut req_ip: Option<Ipv4Addr> = None;

    let mut pos = DHCPV4_HEADER_LEN;
    while pos < request.len() {
        let code = request[pos];
        if code == 0 {
            pos += 1;
            continue;
        }
        if code == 255 {
            break;
        }
        let Some(len_idx) = pos.checked_add(1) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if len_idx >= request.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let opt_len = request[len_idx] as usize;
        let Some(val_start) = pos.checked_add(2) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let Some(end) = val_start.checked_add(opt_len) else {
            return Err(Status::INVALID_ARGUMENT);
        };
        if end > request.len() {
            return Err(Status::INVALID_ARGUMENT);
        }

        match code {
            53 => {
                if opt_len != 1 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                msg_type = Some(
                    Dhcpv4MessageType::from_u8(request[val_start])
                        .ok_or(Status::INVALID_ARGUMENT)?,
                );
            }
            54 => {
                if opt_len != 4 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                req_server_id = Some(Ipv4Addr::new(
                    request[val_start],
                    request[val_start + 1],
                    request[val_start + 2],
                    request[val_start + 3],
                ));
            }
            50 => {
                if opt_len != 4 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                req_ip = Some(Ipv4Addr::new(
                    request[val_start],
                    request[val_start + 1],
                    request[val_start + 2],
                    request[val_start + 3],
                ));
            }
            _ => {}
        }
        pos = end;
    }

    let Some(request_type) = msg_type else {
        return Err(Status::INVALID_ARGUMENT);
    };

    let reply_type = match request_type {
        Dhcpv4MessageType::Discover => Dhcpv4MessageType::Offer,
        Dhcpv4MessageType::Request => {
            if req_server_id.is_some_and(|sid| sid != config.server_ip) {
                return Err(Status::NOT_FOUND);
            }
            if req_ip.is_some_and(|ip| ip != config.offered_ip) {
                Dhcpv4MessageType::Nak
            } else {
                Dhcpv4MessageType::Ack
            }
        }
        _ => return Err(Status::NOT_SUPPORTED),
    };

    reply_buf.fill(0);
    reply_buf[0] = 2;
    reply_buf[1] = 1;
    reply_buf[2] = 6;
    reply_buf[3] = 0;
    reply_buf[4..8].copy_from_slice(&xid.to_be_bytes());
    reply_buf[10..12].copy_from_slice(&flags);
    if reply_type != Dhcpv4MessageType::Nak {
        reply_buf[16..20].copy_from_slice(&config.offered_ip.octets());
        reply_buf[20..24].copy_from_slice(&config.server_ip.octets());
    }
    reply_buf[28..34].copy_from_slice(&client_mac.octets());
    reply_buf[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);

    let mut out = DHCPV4_HEADER_LEN;
    reply_buf[out] = 53;
    reply_buf[out + 1] = 1;
    reply_buf[out + 2] = reply_type as u8;
    out += 3;

    reply_buf[out] = 54;
    reply_buf[out + 1] = 4;
    reply_buf[out + 2..out + 6].copy_from_slice(&config.server_ip.octets());
    out += 6;

    if reply_type != Dhcpv4MessageType::Nak {
        reply_buf[out] = 51;
        reply_buf[out + 1] = 4;
        reply_buf[out + 2..out + 6].copy_from_slice(&config.lease_secs.to_be_bytes());
        out += 6;

        reply_buf[out] = 1;
        reply_buf[out + 1] = 4;
        reply_buf[out + 2..out + 6].copy_from_slice(&config.subnet_mask.octets());
        out += 6;

        if let Some(router) = config.router {
            reply_buf[out] = 3;
            reply_buf[out + 1] = 4;
            reply_buf[out + 2..out + 6].copy_from_slice(&router.octets());
            out += 6;
        }

        if let Some(dns) = config.dns {
            reply_buf[out] = 6;
            reply_buf[out + 1] = 4;
            reply_buf[out + 2..out + 6].copy_from_slice(&dns.octets());
            out += 6;
        }
    }

    reply_buf[out] = 255;

    Ok(Dhcpv4ReplyInfo {
        request_type,
        reply_type,
        xid,
        client_mac,
        broadcast,
        reply_len: DHCPV4_MIN_REPLY_LEN,
    })
}

/// Generic zero-allocation synchronous network link trait.
pub trait NetLink {
    /// Captures the current link state, addressing, and counter snapshot.
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot>;

    /// Applies a new IPv4 provisioning configuration to the link.
    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()>;
}

impl<L: NetLink + ?Sized> NetLink for &mut L {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        (**self).link_snapshot()
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        (**self).set_ipv4_config(config)
    }
}

/// Async twin of [`NetLink`] for asynchronous network stacks and drivers.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncNetLink {
    /// Async counterpart to [`NetLink::link_snapshot`].
    async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot>;

    /// Async counterpart to [`NetLink::set_ipv4_config`].
    async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()>;
}

#[cfg(feature = "async")]
impl<L: AsyncNetLink + ?Sized> AsyncNetLink for &mut L {
    async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot> {
        (**self).link_snapshot_async().await
    }

    async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()> {
        (**self).set_ipv4_config_async(config).await
    }
}

/// The longest Ethernet II frame a link carries by default: a 1500-byte payload behind the
/// 14-byte header, without the frame check sequence.
pub const MAX_ETHERNET_FRAME: usize = 1514;

/// The shortest Ethernet II frame: the header alone.
pub const MIN_ETHERNET_FRAME: usize = 14;

/// A link that moves whole Ethernet II frames: destination MAC first, no frame check sequence.
/// An Ethernet MAC, a USB network function and a radio are all one of these, so a stack written
/// over it runs on any of them.
pub trait EthernetFrames {
    /// Hands one frame to the link to send. `Err(Status::BUSY)` when the link has no room now:
    /// nothing was taken, and the call can be made again. `Err(Status::NO_DEVICE)` while the
    /// link is down. `Err(Status::INVALID_ARGUMENT)` for a frame shorter than
    /// [`MIN_ETHERNET_FRAME`] or longer than [`max_frame`](Self::max_frame). Never waits.
    fn send_frame(&mut self, frame: &[u8]) -> Result<()>;

    /// The next frame the link received, written into `out`: its length, or `None` when none is
    /// waiting. A frame longer than `out` is dropped and counted as a receive error. Never waits.
    fn receive_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>>;

    /// The longest frame the link carries.
    fn max_frame(&self) -> usize {
        MAX_ETHERNET_FRAME
    }
}

impl<L: EthernetFrames + ?Sized> EthernetFrames for &mut L {
    fn send_frame(&mut self, frame: &[u8]) -> Result<()> {
        (**self).send_frame(frame)
    }

    fn receive_frame(&mut self, out: &mut [u8]) -> Result<Option<usize>> {
        (**self).receive_frame(out)
    }

    fn max_frame(&self) -> usize {
        (**self).max_frame()
    }
}

/// Async twin of [`EthernetFrames`], for links that wait on an interrupt.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncEthernetFrames {
    /// Async counterpart to [`EthernetFrames::send_frame`]: waits for room instead of answering
    /// `BUSY`.
    async fn send_frame_async(&mut self, frame: &[u8]) -> Result<()>;

    /// Async counterpart to [`EthernetFrames::receive_frame`]: waits for a frame.
    async fn receive_frame_async(&mut self, out: &mut [u8]) -> Result<usize>;
}

#[cfg(feature = "async")]
impl<L: AsyncEthernetFrames + ?Sized> AsyncEthernetFrames for &mut L {
    async fn send_frame_async(&mut self, frame: &[u8]) -> Result<()> {
        (**self).send_frame_async(frame).await
    }

    async fn receive_frame_async(&mut self, out: &mut [u8]) -> Result<usize> {
        (**self).receive_frame_async(out).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor};

    struct DummyLink {
        snapshot: NetLinkSnapshot,
    }

    impl DummyLink {
        const fn new() -> Self {
            let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
            snap.state = LinkState::Up;
            snap.mac = Some([0x02, 0x00, 0x00, 0x12, 0x34, 0x56]);
            snap.speed_mbps = 100;
            snap.full_duplex = true;
            Self { snapshot: snap }
        }
    }

    impl NetLink for DummyLink {
        fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
            Ok(self.snapshot)
        }

        fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
            let valid = config.validate()?;
            self.snapshot.config = valid;
            match valid {
                Ipv4Config::Dhcp => {
                    self.snapshot.ipv4 = None;
                    self.snapshot.prefix_len = 0;
                    self.snapshot.gateway = None;
                }
                Ipv4Config::Static {
                    addr,
                    prefix_len,
                    gateway,
                    ..
                } => {
                    self.snapshot.ipv4 = Some(addr);
                    self.snapshot.prefix_len = prefix_len;
                    self.snapshot.gateway = gateway;
                }
            }
            Ok(())
        }
    }

    #[cfg(feature = "async")]
    impl AsyncNetLink for DummyLink {
        async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot> {
            self.link_snapshot()
        }

        async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()> {
            self.set_ipv4_config(config)
        }
    }

    #[test]
    fn transport_and_state_wire_names() {
        assert_eq!(LinkTransport::EthernetRmii.as_str(), "ethernet_rmii");
        assert_eq!(LinkTransport::UsbCdcNcm.as_str(), "usb_cdc_ncm");
        assert_eq!(LinkTransport::WifiSta.as_str(), "wifi_sta");
        assert_eq!(LinkTransport::WifiAp.as_str(), "wifi_ap");
        assert_eq!(LinkTransport::UsbUartTunnel.as_str(), "usb_uart_tunnel");

        assert_eq!(LinkState::default(), LinkState::Down);
        assert_eq!(LinkState::Down.as_str(), "down");
        assert_eq!(LinkState::Negotiating.as_str(), "negotiating");
        assert_eq!(LinkState::Up.as_str(), "up");
        assert!(!LinkState::Down.is_up());
        assert!(!LinkState::Negotiating.is_up());
        assert!(LinkState::Up.is_up());
    }

    #[test]
    fn ipv4_addr_conversion_and_netmasks() {
        const ADDR: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 42);
        const PACKED: u32 = ADDR.to_u32();
        const UNPACKED: Ipv4Addr = Ipv4Addr::from_u32(PACKED);

        assert_eq!(ADDR.octets(), [192, 168, 1, 42]);
        assert_eq!(PACKED, 0xC0A8_012A);
        assert_eq!(UNPACKED, ADDR);
        assert!(!ADDR.is_unspecified());
        assert!(Ipv4Addr::UNSPECIFIED.is_unspecified());
        assert_eq!(Ipv4Addr::LOOPBACK, Ipv4Addr::new(127, 0, 0, 1));
        assert!(!Ipv4Addr::LOOPBACK.is_unspecified());

        assert_eq!(
            Ipv4Addr::netmask_from_prefix(0),
            Ok(Ipv4Addr::new(0, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(1),
            Ok(Ipv4Addr::new(128, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(8),
            Ok(Ipv4Addr::new(255, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(16),
            Ok(Ipv4Addr::new(255, 255, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(24),
            Ok(Ipv4Addr::new(255, 255, 255, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(31),
            Ok(Ipv4Addr::new(255, 255, 255, 254))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(32),
            Ok(Ipv4Addr::new(255, 255, 255, 255))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(33),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(255),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn ipv4_config_validation() {
        assert_eq!(Ipv4Config::default(), Ipv4Config::Dhcp);
        assert_eq!(Ipv4Config::Dhcp.validate(), Ok(Ipv4Config::Dhcp));

        let valid = Ipv4Config::Static {
            addr: Ipv4Addr::new(10, 0, 0, 2),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(10, 0, 0, 1)),
            dns: Some(Ipv4Addr::new(1, 1, 1, 1)),
        };
        assert_eq!(valid.validate(), Ok(valid));

        let bad_prefix = Ipv4Config::Static {
            addr: Ipv4Addr::new(10, 0, 0, 2),
            prefix_len: 33,
            gateway: None,
            dns: None,
        };
        assert_eq!(bad_prefix.validate(), Err(Status::INVALID_ARGUMENT));

        let bad_addr = Ipv4Config::Static {
            addr: Ipv4Addr::UNSPECIFIED,
            prefix_len: 24,
            gateway: None,
            dns: None,
        };
        assert_eq!(bad_addr.validate(), Err(Status::INVALID_ARGUMENT));
    }

    #[test]
    fn counters_accumulate_and_saturate() {
        let mut c = NetLinkCounters::zero();
        c.record_tx(1500);
        c.record_tx(64);
        c.record_rx(512);
        c.record_tx_error();
        c.record_rx_error();
        c.record_rx_error();

        assert_eq!(c.tx_bytes, 1564);
        assert_eq!(c.tx_frames, 2);
        assert_eq!(c.rx_bytes, 512);
        assert_eq!(c.rx_frames, 1);
        assert_eq!(c.tx_errors, 1);
        assert_eq!(c.rx_errors, 2);
        assert_eq!(c.total_errors(), 3);

        c.tx_bytes = u64::MAX - 10;
        c.rx_bytes = u64::MAX - 5;
        c.tx_frames = u32::MAX;
        c.rx_frames = u32::MAX;
        c.tx_errors = u32::MAX - 1;
        c.rx_errors = 10;

        c.record_tx(100);
        c.record_rx(100);
        c.record_tx_error();
        c.record_tx_error();
        c.record_rx_error();

        assert_eq!(c.tx_bytes, u64::MAX);
        assert_eq!(c.rx_bytes, u64::MAX);
        assert_eq!(c.tx_frames, u32::MAX);
        assert_eq!(c.rx_frames, u32::MAX);
        assert_eq!(c.tx_errors, u32::MAX);
        assert_eq!(c.rx_errors, 11);
        assert_eq!(c.total_errors(), u32::MAX);
    }

    #[test]
    fn link_flap_stats_transitions_uptime_saturation_and_snapshot_sync() {
        const INITIAL: LinkFlapStats = LinkFlapStats::new();
        let mut stats = INITIAL;
        assert_eq!(stats, LinkFlapStats::default());
        assert!(!stats.link_up);
        assert_eq!(stats.up_transitions, 0);
        assert_eq!(stats.down_transitions, 0);
        assert_eq!(stats.flap_count(), 0);
        assert_eq!(stats.current_uptime_ms(500), 0);
        assert_eq!(stats.total_uptime_ms(500), 0);

        // Duplicate down observation is ignored.
        stats.record_state(false, 250);
        assert_eq!(stats, INITIAL);

        // Down -> Up at t = 1_000 ms.
        stats.record_state(true, 1_000);
        assert!(stats.link_up);
        assert_eq!(stats.up_transitions, 1);
        assert_eq!(stats.down_transitions, 0);
        assert_eq!(stats.flap_count(), 1);
        assert_eq!(stats.last_change_ms, 1_000);
        assert_eq!(stats.current_uptime_ms(1_750), 750);
        assert_eq!(stats.total_uptime_ms(1_750), 750);

        // Duplicate up observation is ignored and does not disturb last_change_ms.
        stats.record_state(true, 2_000);
        assert_eq!(stats.up_transitions, 1);
        assert_eq!(stats.last_change_ms, 1_000);

        // Backwards timestamp saturates to 0 elapsed.
        assert_eq!(stats.current_uptime_ms(900), 0);
        assert_eq!(stats.total_uptime_ms(900), 0);

        // Up -> Down at t = 3_500 ms accumulates 2_500 ms.
        stats.record_state(false, 3_500);
        assert!(!stats.link_up);
        assert_eq!(stats.up_transitions, 1);
        assert_eq!(stats.down_transitions, 1);
        assert_eq!(stats.flap_count(), 2);
        assert_eq!(stats.last_change_ms, 3_500);
        assert_eq!(stats.total_uptime_ms, 2_500);
        assert_eq!(stats.current_uptime_ms(5_000), 0);
        assert_eq!(stats.total_uptime_ms(5_000), 2_500);

        // Second up window at t = 5_000 ms; live total includes previous 2_500 ms.
        stats.record_state(true, 5_000);
        assert_eq!(stats.up_transitions, 2);
        assert_eq!(stats.flap_count(), 3);
        assert_eq!(stats.current_uptime_ms(6_200), 1_200);
        assert_eq!(stats.total_uptime_ms(6_200), 3_700);

        // Traffic & error counters and snapshot synchronization.
        stats.record_tx(1514);
        stats.record_rx(64);
        stats.record_tx_error();
        stats.record_rx_error();
        assert_eq!(stats.counters.tx_bytes, 1514);
        assert_eq!(stats.counters.tx_frames, 1);
        assert_eq!(stats.counters.rx_bytes, 64);
        assert_eq!(stats.counters.rx_frames, 1);
        assert_eq!(stats.counters.tx_errors, 1);
        assert_eq!(stats.counters.rx_errors, 1);

        let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
        stats.apply_counters_to_snapshot(&mut snap);
        assert_eq!(snap.counters, stats.counters);

        snap.counters.record_rx(128);
        stats.sync_counters_from_snapshot(&snap);
        assert_eq!(stats.counters.rx_bytes, 192);
        assert_eq!(stats.counters.rx_frames, 2);

        // Reset preserves link_up and anchors last_change_ms at reset time.
        stats.reset(10_000);
        assert!(stats.link_up);
        assert_eq!(stats.up_transitions, 0);
        assert_eq!(stats.down_transitions, 0);
        assert_eq!(stats.flap_count(), 0);
        assert_eq!(stats.last_change_ms, 10_000);
        assert_eq!(stats.total_uptime_ms, 0);
        assert_eq!(stats.counters, NetLinkCounters::zero());
        assert_eq!(stats.current_uptime_ms(10_400), 400);
        assert_eq!(stats.total_uptime_ms(10_400), 400);

        // Saturation guards for u32 flap counts and u64 uptime.
        stats.up_transitions = u32::MAX;
        stats.down_transitions = u32::MAX;
        assert_eq!(stats.flap_count(), u32::MAX);
        stats.total_uptime_ms = u64::MAX - 10;
        assert_eq!(stats.total_uptime_ms(10_100), u64::MAX);
        stats.record_state(false, 10_100);
        assert_eq!(stats.down_transitions, u32::MAX);
        assert_eq!(stats.total_uptime_ms, u64::MAX);
    }

    #[test]
    fn snapshot_syncs_health_and_metrics_to_registry() {
        let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )
        .unwrap();

        let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Offline);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(0));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));

        snap.state = LinkState::Negotiating;
        snap.counters.tx_errors = 2;
        snap.counters.rx_errors = 3;
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Degraded);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(5));

        snap.state = LinkState::Up;
        snap.speed_mbps = 100;
        snap.full_duplex = true;
        snap.counters.tx_errors = u32::MAX;
        snap.counters.rx_errors = 42;
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Healthy);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(i32::MAX));

        let missing = NetLinkSnapshot::new("eth9", LinkTransport::UsbCdcNcm);
        assert_eq!(missing.sync_to_registry(&mut reg), Err(Status::NOT_FOUND));
    }

    #[test]
    fn net_link_and_blanket_mut_ref_work() {
        let mut dev = DummyLink::new();
        {
            let mut link: &mut dyn NetLink = &mut dev;
            let snap = link.link_snapshot().unwrap();
            assert_eq!(snap.id, "eth0");
            assert_eq!(snap.state, LinkState::Up);

            let cfg = Ipv4Config::Static {
                addr: Ipv4Addr::new(192, 168, 10, 5),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 168, 10, 1)),
                dns: None,
            };
            link.set_ipv4_config(cfg).unwrap();

            // Exercise blanket `impl<L: NetLink + ?Sized> NetLink for &mut L`.
            let nested = &mut link;
            let updated = nested.link_snapshot().unwrap();
            assert_eq!(updated.ipv4, Some(Ipv4Addr::new(192, 168, 10, 5)));
            assert_eq!(updated.prefix_len, 24);
            assert_eq!(updated.gateway, Some(Ipv4Addr::new(192, 168, 10, 1)));
            assert_eq!(
                nested.set_ipv4_config(Ipv4Config::Static {
                    addr: Ipv4Addr::UNSPECIFIED,
                    prefix_len: 24,
                    gateway: None,
                    dns: None,
                }),
                Err(Status::INVALID_ARGUMENT)
            );
        }
        assert_eq!(dev.snapshot.ipv4, Some(Ipv4Addr::new(192, 168, 10, 5)));
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_net_link_and_blanket_mut_ref_work() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut fut = pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("sync test future returned Pending"),
            }
        }

        async fn drive<L: AsyncNetLink>(mut link: L) {
            let initial = link.link_snapshot_async().await.unwrap();
            assert_eq!(initial.id, "eth0");
            assert_eq!(initial.config, Ipv4Config::Dhcp);

            let cfg = Ipv4Config::Static {
                addr: Ipv4Addr::new(10, 20, 30, 40),
                prefix_len: 16,
                gateway: Some(Ipv4Addr::new(10, 20, 0, 1)),
                dns: Some(Ipv4Addr::new(10, 20, 0, 2)),
            };
            link.set_ipv4_config_async(cfg).await.unwrap();
            let updated = link.link_snapshot_async().await.unwrap();
            assert_eq!(updated.ipv4, Some(Ipv4Addr::new(10, 20, 30, 40)));
            assert_eq!(updated.prefix_len, 16);
            assert_eq!(updated.gateway, Some(Ipv4Addr::new(10, 20, 0, 1)));

            assert_eq!(
                link.set_ipv4_config_async(Ipv4Config::Static {
                    addr: Ipv4Addr::new(10, 20, 30, 40),
                    prefix_len: 33,
                    gateway: None,
                    dns: None,
                })
                .await,
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let mut dev = DummyLink::new();
        block_on(drive(&mut dev));
        assert_eq!(dev.snapshot.ipv4, Some(Ipv4Addr::new(10, 20, 30, 40)));
        assert_eq!(dev.snapshot.prefix_len, 16);
    }

    #[test]
    fn mac_addr_flags_conversion_and_format_hex() {
        const RAW: MacAddr = MacAddr::new([0x11, 0x22, 0x33, 0x44, 0xAB, 0x0C]);
        const LAA: MacAddr = RAW.to_locally_administered();

        assert_eq!(MacAddr::default(), MacAddr::ZERO);
        assert_eq!(MacAddr::ZERO.octets(), [0; 6]);
        assert_eq!(MacAddr::BROADCAST.octets(), [0xFF; 6]);

        assert!(MacAddr::ZERO.is_unicast());
        assert!(!MacAddr::ZERO.is_multicast());
        assert!(!MacAddr::ZERO.is_locally_administered());

        assert!(!MacAddr::BROADCAST.is_unicast());
        assert!(MacAddr::BROADCAST.is_multicast());
        assert!(MacAddr::BROADCAST.is_locally_administered());

        assert!(RAW.is_multicast());
        assert!(!RAW.is_unicast());
        assert!(!RAW.is_locally_administered());

        assert_eq!(LAA.octets(), [0x12, 0x22, 0x33, 0x44, 0xAB, 0x0C]);
        assert!(LAA.is_unicast());
        assert!(!LAA.is_multicast());
        assert!(LAA.is_locally_administered());
        assert_eq!(
            MacAddr::ZERO.to_locally_administered().octets(),
            [0x02, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            MacAddr::BROADCAST.to_locally_administered().octets(),
            [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
        );

        let mut buf = [0xFFu8; 17];
        assert_eq!(RAW.format_hex(&mut buf), "11:22:33:44:ab:0c");
        assert_eq!(MacAddr::ZERO.format_hex(&mut buf), "00:00:00:00:00:00");
        assert_eq!(MacAddr::BROADCAST.format_hex(&mut buf), "ff:ff:ff:ff:ff:ff");
    }

    #[test]
    fn usb_ncm_identity_determinism_and_invariants() {
        const SAMPLE: [u8; 6] = [0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE];
        const ID_CONST: UsbNcmIdentity = UsbNcmIdentity::from_efuse_mac(SAMPLE);

        let id = UsbNcmIdentity::from_efuse_mac(SAMPLE);
        assert_eq!(id, ID_CONST);
        assert_eq!(id.suffix_hex, *b"0abcde");
        assert_eq!(id.suffix_str(), "0abcde");
        assert_eq!(id.prefix_len, USB_NCM_PREFIX_LEN);
        assert_eq!(
            id.device_ipv4_config(),
            Ipv4Config::Static {
                addr: id.device_ip,
                prefix_len: USB_NCM_PREFIX_LEN,
                gateway: None,
                dns: None,
            }
        );
        assert_eq!(
            id.device_ipv4_config().validate(),
            Ok(id.device_ipv4_config())
        );

        let cases = [
            [0x00; 6],
            [0xFF; 6],
            [0x01, 0x00, 0x00, 0x00, 0x00, 0x00],
            [0x02, 0x00, 0x00, 0x00, 0x00, 0x00],
            [0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF],
            SAMPLE,
        ];
        for mac in cases {
            let ident = UsbNcmIdentity::from_efuse_mac(mac);
            assert!(ident.device_mac.is_unicast());
            assert!(ident.device_mac.is_locally_administered());
            assert!(ident.host_mac.is_unicast());
            assert!(ident.host_mac.is_locally_administered());
            assert_ne!(ident.device_mac, ident.host_mac);
            assert!((1..=254).contains(&ident.subnet_octet));
            assert_eq!(
                ident.device_ip,
                Ipv4Addr::new(
                    USB_NCM_SUBNET_OCTET_0,
                    USB_NCM_SUBNET_OCTET_1,
                    ident.subnet_octet,
                    1,
                )
            );
            assert_eq!(
                ident.host_ip,
                Ipv4Addr::new(
                    USB_NCM_SUBNET_OCTET_0,
                    USB_NCM_SUBNET_OCTET_1,
                    ident.subnet_octet,
                    2,
                )
            );
        }
    }

    #[test]
    fn usb_ncm_identity_distinct_subnets_for_distinct_macs() {
        const MACS: [[u8; 6]; 5] = [
            [0x10, 0x22, 0x33, 0x44, 0x55, 0x66],
            [0x10, 0x22, 0x33, 0x44, 0x55, 0x67],
            [0x24, 0x50, 0x60, 0x9A, 0xBC, 0xDE],
            [0x7D, 0x80, 0x90, 0x00, 0x11, 0x22],
            [0xDC, 0xAA, 0x0C, 0xFE, 0xDC, 0xBA],
        ];

        let ids = [
            UsbNcmIdentity::from_efuse_mac(MACS[0]),
            UsbNcmIdentity::from_efuse_mac(MACS[1]),
            UsbNcmIdentity::from_efuse_mac(MACS[2]),
            UsbNcmIdentity::from_efuse_mac(MACS[3]),
            UsbNcmIdentity::from_efuse_mac(MACS[4]),
        ];

        for (i, a) in ids.iter().enumerate() {
            assert!((1..=254).contains(&a.subnet_octet));
            for b in &ids[i + 1..] {
                assert_ne!(a.subnet_octet, b.subnet_octet);
                assert_ne!(a.device_ip, b.device_ip);
                assert_ne!(a.host_ip, b.host_ip);
            }
        }
    }

    #[test]
    fn usb_ncm_identity_format_hostname_and_validation() {
        let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);

        let mut exact = [0u8; 11];
        assert_eq!(
            id.format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut exact),
            Ok("node-0abcde")
        );

        let mut wide = [0xFFu8; 64];
        assert_eq!(id.format_hostname("cam", &mut wide), Ok("cam-0abcde"));

        let max_prefix = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(max_prefix.len(), 56);
        let formatted = id.format_hostname(max_prefix, &mut wide).unwrap();
        assert_eq!(formatted.len(), 63);
        assert!(formatted.ends_with("-0abcde"));

        let too_long = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(too_long.len(), 57);
        assert_eq!(
            id.format_hostname(too_long, &mut wide),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            id.format_hostname("", &mut wide),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut short = [0u8; 10];
        assert_eq!(
            id.format_hostname(DEFAULT_HOSTNAME_PREFIX, &mut short),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut empty = [];
        assert_eq!(
            id.format_hostname("cam", &mut empty),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }

    #[test]
    fn usb_ncm_identity_to_snapshot() {
        const ID: UsbNcmIdentity =
            UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x44, 0x55, 0x66]);
        const SNAP: NetLinkSnapshot = ID.to_snapshot("usb0", LinkState::Up);
        let snap = SNAP;

        assert_eq!(snap.id, "usb0");
        assert_eq!(snap.transport, LinkTransport::UsbCdcNcm);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.mac, Some(ID.device_mac.octets()));
        assert_eq!(snap.speed_mbps, 0);
        assert!(!snap.full_duplex);
        assert_eq!(snap.ipv4, Some(ID.device_ip));
        assert_eq!(snap.prefix_len, USB_NCM_PREFIX_LEN);
        assert_eq!(snap.gateway, None);
        assert_eq!(snap.config, ID.device_ipv4_config());
        assert_eq!(snap.counters, NetLinkCounters::zero());
    }

    fn build_dhcpv4_request(
        xid: u32,
        flags: u16,
        client_mac: [u8; 6],
        options: &[u8],
        out: &mut [u8; DHCPV4_MIN_REPLY_LEN],
    ) -> usize {
        out.fill(0);
        out[0] = 1;
        out[1] = 1;
        out[2] = 6;
        out[4..8].copy_from_slice(&xid.to_be_bytes());
        out[10..12].copy_from_slice(&flags.to_be_bytes());
        out[28..34].copy_from_slice(&client_mac);
        out[236..240].copy_from_slice(&DHCPV4_MAGIC_COOKIE);
        let end = DHCPV4_HEADER_LEN + options.len();
        out[DHCPV4_HEADER_LEN..end].copy_from_slice(options);
        end
    }

    #[test]
    fn dhcpv4_constants_message_types_and_config_validation() {
        let server_port = DHCPV4_SERVER_PORT;
        let client_port = DHCPV4_CLIENT_PORT;
        let header_len = DHCPV4_HEADER_LEN;
        let min_reply_len = DHCPV4_MIN_REPLY_LEN;
        let cookie = DHCPV4_MAGIC_COOKIE;
        let lease_secs = DEFAULT_DHCPV4_LEASE_SECS;

        assert_eq!(server_port, 67);
        assert_eq!(client_port, 68);
        assert_eq!(header_len, 240);
        assert_eq!(min_reply_len, 300);
        assert_eq!(cookie, [0x63, 0x82, 0x53, 0x63]);
        assert_eq!(lease_secs, 3600);

        assert_eq!(Dhcpv4MessageType::from_u8(0), None);
        assert_eq!(
            Dhcpv4MessageType::from_u8(1),
            Some(Dhcpv4MessageType::Discover)
        );
        assert_eq!(
            Dhcpv4MessageType::from_u8(2),
            Some(Dhcpv4MessageType::Offer)
        );
        assert_eq!(
            Dhcpv4MessageType::from_u8(3),
            Some(Dhcpv4MessageType::Request)
        );
        assert_eq!(
            Dhcpv4MessageType::from_u8(4),
            Some(Dhcpv4MessageType::Decline)
        );
        assert_eq!(Dhcpv4MessageType::from_u8(5), Some(Dhcpv4MessageType::Ack));
        assert_eq!(Dhcpv4MessageType::from_u8(6), Some(Dhcpv4MessageType::Nak));
        assert_eq!(
            Dhcpv4MessageType::from_u8(7),
            Some(Dhcpv4MessageType::Release)
        );
        assert_eq!(
            Dhcpv4MessageType::from_u8(8),
            Some(Dhcpv4MessageType::Inform)
        );
        assert_eq!(Dhcpv4MessageType::from_u8(9), None);
        assert_eq!(Dhcpv4MessageType::from_u8(255), None);

        assert_eq!(Dhcpv4MessageType::Discover as u8, 1);
        assert_eq!(Dhcpv4MessageType::Offer as u8, 2);
        assert_eq!(Dhcpv4MessageType::Request as u8, 3);
        assert_eq!(Dhcpv4MessageType::Decline as u8, 4);
        assert_eq!(Dhcpv4MessageType::Ack as u8, 5);
        assert_eq!(Dhcpv4MessageType::Nak as u8, 6);
        assert_eq!(Dhcpv4MessageType::Release as u8, 7);
        assert_eq!(Dhcpv4MessageType::Inform as u8, 8);

        const BASE_CFG: Dhcpv4OfferConfig = Dhcpv4OfferConfig::new(
            Ipv4Addr::new(10, 42, 7, 1),
            Ipv4Addr::new(10, 42, 7, 2),
            Ipv4Addr::new(255, 255, 255, 252),
            Some(Ipv4Addr::new(10, 42, 7, 1)),
            DEFAULT_DHCPV4_LEASE_SECS,
        );
        let base_cfg = BASE_CFG;
        assert_eq!(base_cfg.validate(), Ok(base_cfg));
        assert_eq!(base_cfg.dns, None);

        let with_dns = base_cfg.with_dns(Ipv4Addr::new(1, 1, 1, 1));
        assert_eq!(with_dns.dns, Some(Ipv4Addr::new(1, 1, 1, 1)));
        assert_eq!(with_dns.validate(), Ok(with_dns));

        let mut bad_prefix_id =
            UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x44, 0x55, 0x66]);
        bad_prefix_id.prefix_len = 99;
        let fallback_cfg = Dhcpv4OfferConfig::from_usb_ncm(&bad_prefix_id);
        assert_eq!(fallback_cfg.subnet_mask, Ipv4Addr::new(255, 255, 255, 252));

        let bad_server = Dhcpv4OfferConfig {
            server_ip: Ipv4Addr::UNSPECIFIED,
            ..base_cfg
        };
        assert_eq!(bad_server.validate(), Err(Status::INVALID_ARGUMENT));

        let bad_offered = Dhcpv4OfferConfig {
            offered_ip: Ipv4Addr::UNSPECIFIED,
            ..base_cfg
        };
        assert_eq!(bad_offered.validate(), Err(Status::INVALID_ARGUMENT));

        let bad_mask = Dhcpv4OfferConfig {
            subnet_mask: Ipv4Addr::UNSPECIFIED,
            ..base_cfg
        };
        assert_eq!(bad_mask.validate(), Err(Status::INVALID_ARGUMENT));

        let same_ip = Dhcpv4OfferConfig {
            offered_ip: base_cfg.server_ip,
            ..base_cfg
        };
        assert_eq!(same_ip.validate(), Err(Status::INVALID_ARGUMENT));

        let zero_lease = Dhcpv4OfferConfig {
            lease_secs: 0,
            ..base_cfg
        };
        assert_eq!(zero_lease.validate(), Err(Status::INVALID_ARGUMENT));

        let mut req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let req_len = build_dhcpv4_request(
            0x0102_0304,
            0x8000,
            [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
            &[53, 1, 1, 255],
            &mut req,
        );
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];
        assert_eq!(
            handle_dhcpv4_request(&same_ip, &req[..req_len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            handle_dhcpv4_request(&zero_lease, &req[..req_len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            handle_dhcpv4_request(&bad_server, &req[..req_len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn dhcpv4_discover_produces_offer_for_usb_ncm_slash30_and_slash24() {
        const ID: UsbNcmIdentity =
            UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x0A, 0xBC, 0xDE]);
        const CFG_30: Dhcpv4OfferConfig = Dhcpv4OfferConfig::from_usb_ncm(&ID);
        const CFG_24: Dhcpv4OfferConfig =
            Dhcpv4OfferConfig::from_usb_ncm_slash24(&ID).with_dns(Ipv4Addr::new(9, 9, 9, 9));

        let id = ID;
        let cfg_30 = CFG_30;
        let cfg_24 = CFG_24;
        let s = id.device_ip.octets();
        let h = id.host_ip.octets();
        let lease = DEFAULT_DHCPV4_LEASE_SECS.to_be_bytes();

        assert_eq!(cfg_30.server_ip, id.device_ip);
        assert_eq!(cfg_30.offered_ip, id.host_ip);
        assert_eq!(cfg_30.subnet_mask, Ipv4Addr::new(255, 255, 255, 252));
        assert_eq!(cfg_30.router, Some(id.device_ip));
        assert_eq!(cfg_30.dns, None);
        assert_eq!(cfg_30.lease_secs, DEFAULT_DHCPV4_LEASE_SECS);

        assert_eq!(cfg_24.server_ip, id.device_ip);
        assert_eq!(cfg_24.offered_ip, id.host_ip);
        assert_eq!(cfg_24.subnet_mask, Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(cfg_24.router, Some(id.device_ip));
        assert_eq!(cfg_24.dns, Some(Ipv4Addr::new(9, 9, 9, 9)));
        assert_eq!(cfg_24.lease_secs, DEFAULT_DHCPV4_LEASE_SECS);

        let mut req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let req_len = build_dhcpv4_request(
            0x1234_5678,
            0x8000,
            id.host_mac.octets(),
            &[53, 1, 1, 255],
            &mut req,
        );

        let mut reply = [0xAAu8; DHCPV4_MIN_REPLY_LEN];
        let info = handle_dhcpv4_request(&cfg_30, &req[..req_len], &mut reply).unwrap();
        assert_eq!(info.request_type, Dhcpv4MessageType::Discover);
        assert_eq!(info.reply_type, Dhcpv4MessageType::Offer);
        assert_eq!(info.xid, 0x1234_5678);
        assert_eq!(info.client_mac, id.host_mac);
        assert!(info.broadcast);
        assert_eq!(info.reply_len, DHCPV4_MIN_REPLY_LEN);

        // Verify BOOTP header fields.
        assert_eq!(reply[0], 2);
        assert_eq!(reply[1], 1);
        assert_eq!(reply[2], 6);
        assert_eq!(reply[3], 0);
        assert_eq!(reply[4..8], 0x1234_5678u32.to_be_bytes());
        assert_eq!(reply[8..10], [0, 0]);
        assert_eq!(reply[10..12], [0x80, 0x00]);
        assert_eq!(reply[12..16], [0; 4]);
        assert_eq!(reply[16..20], h);
        assert_eq!(reply[20..24], s);
        assert_eq!(reply[24..28], [0; 4]);
        assert_eq!(reply[28..34], id.host_mac.octets());
        assert_eq!(reply[34..236], [0u8; 202]);
        assert_eq!(reply[236..240], DHCPV4_MAGIC_COOKIE);

        // Verify /30 TLV options: 53, 54, 51, 1, 3, 255.
        assert_eq!(reply[240..243], [53, 1, 2]);
        assert_eq!(reply[243..249], [54, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(
            reply[249..255],
            [51, 4, lease[0], lease[1], lease[2], lease[3]]
        );
        assert_eq!(reply[255..261], [1, 4, 255, 255, 255, 252]);
        assert_eq!(reply[261..267], [3, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(reply[267], 255);
        assert_eq!(reply[268..300], [0u8; 32]);

        // Verify /24 config with DNS option 6 and unicast flags.
        let req_len_unicast = build_dhcpv4_request(
            0xCAFE_BABE,
            0x0000,
            id.host_mac.octets(),
            &[53, 1, 1, 255],
            &mut req,
        );
        reply.fill(0x55);
        let info_24 = handle_dhcpv4_request(&cfg_24, &req[..req_len_unicast], &mut reply).unwrap();
        assert_eq!(info_24.request_type, Dhcpv4MessageType::Discover);
        assert_eq!(info_24.reply_type, Dhcpv4MessageType::Offer);
        assert_eq!(info_24.xid, 0xCAFE_BABE);
        assert_eq!(info_24.client_mac, id.host_mac);
        assert!(!info_24.broadcast);
        assert_eq!(info_24.reply_len, DHCPV4_MIN_REPLY_LEN);
        assert_eq!(reply[10..12], [0x00, 0x00]);
        assert_eq!(reply[16..20], h);
        assert_eq!(reply[20..24], s);

        // Verify /24 TLV options: 53, 54, 51, 1, 3, 6, 255.
        assert_eq!(reply[240..243], [53, 1, 2]);
        assert_eq!(reply[243..249], [54, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(
            reply[249..255],
            [51, 4, lease[0], lease[1], lease[2], lease[3]]
        );
        assert_eq!(reply[255..261], [1, 4, 255, 255, 255, 0]);
        assert_eq!(reply[261..267], [3, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(reply[267..273], [6, 4, 9, 9, 9, 9]);
        assert_eq!(reply[273], 255);
        assert_eq!(reply[274..300], [0u8; 26]);

        // Verify config with neither router nor DNS omits options 3 and 6.
        let bare_cfg = Dhcpv4OfferConfig::new(
            id.device_ip,
            id.host_ip,
            Ipv4Addr::new(255, 255, 255, 252),
            None,
            600,
        );
        let sl = 600u32.to_be_bytes();
        reply.fill(0xCC);
        handle_dhcpv4_request(&bare_cfg, &req[..req_len_unicast], &mut reply).unwrap();
        assert_eq!(reply[240..243], [53, 1, 2]);
        assert_eq!(reply[243..249], [54, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(reply[249..255], [51, 4, sl[0], sl[1], sl[2], sl[3]]);
        assert_eq!(reply[255..261], [1, 4, 255, 255, 255, 252]);
        assert_eq!(reply[261], 255);
        assert_eq!(reply[262..300], [0u8; 38]);
    }

    #[test]
    fn dhcpv4_request_produces_ack_nak_or_not_found() {
        let id = UsbNcmIdentity::from_efuse_mac([0x10, 0x22, 0x33, 0x44, 0x55, 0x66]);
        let cfg = Dhcpv4OfferConfig::from_usb_ncm(&id);
        let s = cfg.server_ip.octets();
        let h = cfg.offered_ip.octets();
        let lease = cfg.lease_secs.to_be_bytes();

        let mut req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // Matching server ID and requested IP -> DHCPACK.
        let ack_opts = [
            53, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, h[0], h[1], h[2], h[3], 255,
        ];
        let req_len = build_dhcpv4_request(
            0xDEAD_BEEF,
            0x0000,
            id.host_mac.octets(),
            &ack_opts,
            &mut req,
        );
        reply.fill(0xEE);
        let info = handle_dhcpv4_request(&cfg, &req[..req_len], &mut reply).unwrap();
        assert_eq!(info.request_type, Dhcpv4MessageType::Request);
        assert_eq!(info.reply_type, Dhcpv4MessageType::Ack);
        assert_eq!(info.xid, 0xDEAD_BEEF);
        assert_eq!(info.client_mac, id.host_mac);
        assert!(!info.broadcast);
        assert_eq!(info.reply_len, DHCPV4_MIN_REPLY_LEN);
        assert_eq!(reply[16..20], h);
        assert_eq!(reply[20..24], s);
        assert_eq!(reply[240..243], [53, 1, 5]);
        assert_eq!(reply[243..249], [54, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(
            reply[249..255],
            [51, 4, lease[0], lease[1], lease[2], lease[3]]
        );
        assert_eq!(reply[255..261], [1, 4, 255, 255, 255, 252]);
        assert_eq!(reply[261..267], [3, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(reply[267], 255);
        assert_eq!(reply[268..300], [0u8; 32]);

        // Renewal DHCPREQUEST without options 50/54 -> DHCPACK.
        let renew_len = build_dhcpv4_request(
            0x0000_0042,
            0x0000,
            id.host_mac.octets(),
            &[53, 1, 3, 255],
            &mut req,
        );
        let renew_info = handle_dhcpv4_request(&cfg, &req[..renew_len], &mut reply).unwrap();
        assert_eq!(renew_info.reply_type, Dhcpv4MessageType::Ack);
        assert_eq!(reply[16..20], h);
        assert_eq!(reply[240..243], [53, 1, 5]);

        // Wrong requested IP -> DHCPNAK with yiaddr == 0.0.0.0 and options 53=6, 54, 255.
        let nak_opts = [
            53, 1, 3, 54, 4, s[0], s[1], s[2], s[3], 50, 4, 192, 168, 99, 99, 255,
        ];
        let nak_len = build_dhcpv4_request(
            0x5566_7788,
            0x8000,
            id.host_mac.octets(),
            &nak_opts,
            &mut req,
        );
        reply.fill(0xFF);
        let nak_info = handle_dhcpv4_request(&cfg, &req[..nak_len], &mut reply).unwrap();
        assert_eq!(nak_info.request_type, Dhcpv4MessageType::Request);
        assert_eq!(nak_info.reply_type, Dhcpv4MessageType::Nak);
        assert_eq!(nak_info.xid, 0x5566_7788);
        assert_eq!(nak_info.client_mac, id.host_mac);
        assert!(nak_info.broadcast);
        assert_eq!(nak_info.reply_len, DHCPV4_MIN_REPLY_LEN);
        assert_eq!(reply[0], 2);
        assert_eq!(reply[10..12], [0x80, 0x00]);
        assert_eq!(reply[16..20], [0, 0, 0, 0]);
        assert_eq!(reply[20..24], [0, 0, 0, 0]);
        assert_eq!(reply[28..34], id.host_mac.octets());
        assert_eq!(reply[236..240], DHCPV4_MAGIC_COOKIE);
        assert_eq!(reply[240..243], [53, 1, 6]);
        assert_eq!(reply[243..249], [54, 4, s[0], s[1], s[2], s[3]]);
        assert_eq!(reply[249], 255);
        assert_eq!(reply[250..300], [0u8; 50]);

        // Different server ID -> Err(Status::NOT_FOUND).
        let other_sid_opts = [
            53, 1, 3, 54, 4, 192, 168, 1, 1, 50, 4, h[0], h[1], h[2], h[3], 255,
        ];
        let other_len = build_dhcpv4_request(
            0x9999_0001,
            0x0000,
            id.host_mac.octets(),
            &other_sid_opts,
            &mut req,
        );
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..other_len], &mut reply),
            Err(Status::NOT_FOUND)
        );
    }

    #[test]
    fn dhcpv4_preserves_broadcast_flag_and_skips_pad_options() {
        let id = UsbNcmIdentity::from_efuse_mac([0x24, 0x50, 0x60, 0x9A, 0xBC, 0xDE]);
        let cfg = Dhcpv4OfferConfig::from_usb_ncm(&id);

        // Leading PADs, unknown option 55, PAD, option 53, PAD, END, then trailing bytes after END.
        let opts = [
            0, 0, 55, 3, 1, 3, 6, 0, 53, 1, 1, 0, 255, 0xDE, 0xAD, 0xBE, 0xEF,
        ];
        let mut req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        let len_bcast =
            build_dhcpv4_request(0x1122_3344, 0x8001, id.host_mac.octets(), &opts, &mut req);
        let info_bcast = handle_dhcpv4_request(&cfg, &req[..len_bcast], &mut reply).unwrap();
        assert!(info_bcast.broadcast);
        assert_eq!(info_bcast.reply_type, Dhcpv4MessageType::Offer);
        assert_eq!(reply[10..12], [0x80, 0x01]);

        let len_ucast =
            build_dhcpv4_request(0x1122_3345, 0x0001, id.host_mac.octets(), &opts, &mut req);
        let info_ucast = handle_dhcpv4_request(&cfg, &req[..len_ucast], &mut reply).unwrap();
        assert!(!info_ucast.broadcast);
        assert_eq!(info_ucast.reply_type, Dhcpv4MessageType::Offer);
        assert_eq!(reply[10..12], [0x00, 0x01]);
    }

    #[test]
    fn dhcpv4_rejects_malformed_and_unsupported_packets() {
        let id = UsbNcmIdentity::from_efuse_mac([0x7D, 0x80, 0x90, 0x00, 0x11, 0x22]);
        let cfg = Dhcpv4OfferConfig::from_usb_ncm(&id);
        let mut req = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut reply = [0u8; DHCPV4_MIN_REPLY_LEN];

        // Truncated packet (< 240 bytes).
        assert_eq!(
            handle_dhcpv4_request(&cfg, &[], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            handle_dhcpv4_request(&cfg, &[0u8; DHCPV4_HEADER_LEN - 1], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong BOOTP op (2 = BOOTREPLY).
        let len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[53, 1, 1, 255], &mut req);
        req[0] = 2;
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad htype.
        let len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[53, 1, 1, 255], &mut req);
        req[1] = 2;
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad hlen.
        let len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[53, 1, 1, 255], &mut req);
        req[2] = 8;
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wrong magic cookie.
        let len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[53, 1, 1, 255], &mut req);
        req[239] ^= 0x01;
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Missing option 53 (bare header and PAD+END only).
        let bare_len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[], &mut req);
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..bare_len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );
        let pad_only_len = build_dhcpv4_request(1, 0, id.host_mac.octets(), &[0, 0, 255], &mut req);
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..pad_only_len], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Truncated TLV option (missing length byte).
        let trunc_code =
            build_dhcpv4_request(1, 0, id.host_mac.octets(), &[53, 1, 1, 55], &mut req);
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..trunc_code], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Truncated TLV option (payload shorter than declared length).
        let trunc_val = build_dhcpv4_request(
            1,
            0,
            id.host_mac.octets(),
            &[53, 1, 1, 50, 4, 10, 42, 1],
            &mut req,
        );
        assert_eq!(
            handle_dhcpv4_request(&cfg, &req[..trunc_val], &mut reply),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad lengths for options 53/54/50 and unknown option 53 values.
        for bad_opts in [
            &[53u8, 0, 255][..],
            &[53, 2, 1, 0, 255][..],
            &[53, 1, 0, 255][..],
            &[53, 1, 9, 255][..],
            &[53, 1, 3, 54, 3, 10, 42, 1, 255][..],
            &[53, 1, 3, 50, 2, 10, 42, 255][..],
        ] {
            let bad_len = build_dhcpv4_request(1, 0, id.host_mac.octets(), bad_opts, &mut req);
            assert_eq!(
                handle_dhcpv4_request(&cfg, &req[..bad_len], &mut reply),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-request message types -> Err(Status::NOT_SUPPORTED).
        for unsupported in [
            Dhcpv4MessageType::Offer,
            Dhcpv4MessageType::Decline,
            Dhcpv4MessageType::Ack,
            Dhcpv4MessageType::Nak,
            Dhcpv4MessageType::Release,
            Dhcpv4MessageType::Inform,
        ] {
            let unsup_len = build_dhcpv4_request(
                1,
                0,
                id.host_mac.octets(),
                &[53, 1, unsupported as u8, 255],
                &mut req,
            );
            assert_eq!(
                handle_dhcpv4_request(&cfg, &req[..unsup_len], &mut reply),
                Err(Status::NOT_SUPPORTED)
            );
        }
    }
}
