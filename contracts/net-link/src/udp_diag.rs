//! Zero-allocation `#![no_std]` UDP diagnostic responder for `"PING"`, `"HLTH"`, `"PEER"`,
//! `"STAT"`, `"LLDP"`, `"TIME"`, `"MDNS"`, `"ARPS"`, `"IGMP"`, `"SECU"`, `"BEAC"`, `"DHCP"`,
//! and `"SUMM"` probes.
//!
//! [`UdpDiagResponder`] inspects incoming Ethernet II + IPv4 + UDP frames addressed to a
//! configured diagnostic port (default [`DEFAULT_UDP_DIAG_PORT`], `5811`) and writes unicast
//! replies directly into a caller-provided buffer:
//!
//! - `"PING"` (`4` bytes) -> `"PONG"` (`4` bytes).
//! - `"HLTH"` (`4` bytes) -> 64-byte `"NLH1"` [`crate::LanHealthBeacon`] encoded from a
//!   [`LanHealthSnapshot`].
//! - `"PEER"` (`4` bytes) -> 48-byte `"NLP1"` [`LanFleetPeersWire`] encoded from an optional
//!   [`LanHealthFleetSummary`].
//! - `"STAT"` (`4` bytes) -> 88-byte `"NLS1"` [`LanStackCountersSnapshot`] encoded from live
//!   stack counters (or fallback counters derived from [`LanHealthSnapshot`]).
//! - `"LLDP"` (`4` bytes) -> 128-byte `"NLL1"` [`LanLldpSummarySnapshot`] encoded from an
//!   optional LLDP neighbor-table summary.
//! - `"TIME"` (`4` bytes) -> 88-byte `"NLT1"` [`LanTimeSyncSummarySnapshot`] encoded from an
//!   optional PTPv2/SNTP clock-sync summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"MDNS"` (`4` bytes) -> 128-byte `"NLM1"` [`LanMdnsSummarySnapshot`] encoded from an
//!   optional mDNS peer-table summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"ARPS"` (`4` bytes) -> 48-byte `"NLA1"` [`LanArpSummarySnapshot`] encoded from an
//!   optional ARP neighbor-table summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"IGMP"` (`4` bytes) -> 64-byte `"NLI1"` [`LanIgmpSummarySnapshot`] encoded from an
//!   optional IGMPv2 multicast membership summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"SECU"` (`4` bytes) -> 64-byte `"NLW1"` [`LanSecuSummarySnapshot`] encoded from an
//!   optional WoL / ACD / ACL security summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"BEAC"` (`4` bytes) -> 64-byte `"NLB1"` [`LanBeaconSummarySnapshot`] encoded from an
//!   optional fleet-beacon TX/RX summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"DHCP"` (`4` bytes) -> 64-byte `"NLD1"` [`LanDhcpSummarySnapshot`] encoded from an
//!   optional DHCPv4 / Auto-IP lease summary (or fallback derived from [`LanHealthSnapshot`]).
//! - `"SUMM"` (`4` bytes) -> 64-byte `"NLSU"` [`LanFullSummarySnapshot`] encoded from an
//!   optional unified node health summary (or fallback derived from [`LanHealthSnapshot`]).
//!
//! Uses no heap allocation, `core::fmt`, floating-point math, 64-bit division, variable 64-bit
//! shifts, or `unsafe` code.

use crate::acd::{AcdMonitor, AcdState};
use crate::acl::NetAclFilter;
use crate::arp_cache::ArpNeighborCache;
use crate::auto_ip::{AutoIpManager, AutoIpMode};
use crate::dhcpv4_client::Dhcpv4ClientState;
use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::health::{
    LAN_HEALTH_BEACON_LEN, LAN_SUBSYSTEM_ACD, LAN_SUBSYSTEM_ACL, LAN_SUBSYSTEM_ARP,
    LAN_SUBSYSTEM_BEACON_RX, LAN_SUBSYSTEM_BEACON_TX, LAN_SUBSYSTEM_HEALTH_PEERS,
    LAN_SUBSYSTEM_IGMP, LAN_SUBSYSTEM_LLDP_RX, LAN_SUBSYSTEM_LLDP_TX, LAN_SUBSYSTEM_MDNS,
    LAN_SUBSYSTEM_PTP, LAN_SUBSYSTEM_SNTP, LAN_SUBSYSTEM_UDP_DIAG, LAN_SUBSYSTEM_WOL,
    LanHealthSnapshot, LanHealthVerdict, encode_lan_health_beacon,
};
use crate::health_peers::LanHealthFleetSummary;
use crate::igmp::{IgmpV2Client, is_joinable_multicast_group};
use crate::lldp::{LldpNeighbor, LldpNeighborTable};
use crate::mdns_peers::MdnsPeerCache;
use crate::ptp::{PtpTransport, PtpV2Client};
use crate::sntp_client::{SNTP_MAX_STRATUM, SntpClockSample};
use crate::telemetry_udp::crc32c;
use crate::udp_beacon::{UdpBroadcastBeacon, UdpBroadcastBeaconRx, is_ipv4_multicast};
use crate::wol::WolDetector;
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Default UDP diagnostic responder destination port (`5811`).
pub const DEFAULT_UDP_DIAG_PORT: u16 = 5811;

/// Four-byte ASCII command payload requesting a `"PONG"` liveness reply.
pub const UDP_DIAG_CMD_PING: [u8; 4] = *b"PING";

/// Four-byte ASCII reply payload returned for [`UDP_DIAG_CMD_PING`].
pub const UDP_DIAG_REPLY_PONG: [u8; 4] = *b"PONG";

/// Four-byte ASCII command payload requesting a 64-byte `"NLH1"` health beacon reply.
pub const UDP_DIAG_CMD_HEALTH: [u8; 4] = *b"HLTH";

/// Four-byte ASCII command payload requesting a 48-byte `"NLP1"` fleet-peer summary reply.
pub const UDP_DIAG_CMD_PEER: [u8; 4] = *b"PEER";

/// Four-byte ASCII command payload requesting an 88-byte `"NLS1"` LAN-stack counter snapshot reply.
pub const UDP_DIAG_CMD_STAT: [u8; 4] = *b"STAT";

/// Four-byte ASCII command payload requesting a 128-byte `"NLL1"` LLDP neighbor-table summary
/// reply.
pub const UDP_DIAG_CMD_LLDP: [u8; 4] = *b"LLDP";

/// Four-byte ASCII command payload requesting an 88-byte `"NLT1"` PTPv2/SNTP clock-sync summary
/// reply.
pub const UDP_DIAG_CMD_TIME: [u8; 4] = *b"TIME";

/// Four-byte ASCII command payload requesting a 128-byte `"NLM1"` mDNS peer-table summary reply.
pub const UDP_DIAG_CMD_MDNS: [u8; 4] = *b"MDNS";

/// Four-byte ASCII command payload requesting a 48-byte `"NLA1"` ARP neighbor-table summary reply.
pub const UDP_DIAG_CMD_ARPS: [u8; 4] = *b"ARPS";

/// Four-byte ASCII command payload requesting a 64-byte `"NLI1"` IGMPv2 multicast group summary
/// reply.
pub const UDP_DIAG_CMD_IGMP: [u8; 4] = *b"IGMP";

/// Four-byte ASCII command payload requesting a 64-byte `"NLW1"` WoL / ACD / ACL security summary
/// reply.
pub const UDP_DIAG_CMD_SECU: [u8; 4] = *b"SECU";

/// Four-byte ASCII command payload requesting a 64-byte `"NLB1"` fleet-beacon TX/RX summary reply.
pub const UDP_DIAG_CMD_BEAC: [u8; 4] = *b"BEAC";

/// Four-byte ASCII command payload requesting a 64-byte `"NLD1"` DHCPv4 / Auto-IP lease summary
/// reply.
pub const UDP_DIAG_CMD_DHCP: [u8; 4] = *b"DHCP";

/// Four-byte ASCII command payload requesting a 64-byte `"NLSU"` unified node health summary
/// reply.
pub const UDP_DIAG_CMD_SUMM: [u8; 4] = *b"SUMM";

/// Four-byte magic prefix for compact binary LAN fleet-peer summary payloads (`"NLP1"`).
pub const LAN_FLEET_PEERS_MAGIC: [u8; 4] = *b"NLP1";

/// Wire format version for `"NLP1"` LAN fleet-peer summary payloads (`1`).
pub const LAN_FLEET_PEERS_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLP1"` LAN fleet-peer summary payload (`48`).
pub const LAN_FLEET_PEERS_WIRE_LEN: usize = 48;

/// Flag bit indicating that a [`crate::LanHealthPeerTable`] is installed and tracking peers.
pub const LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED: u8 = 1 << 0;

/// Four-byte magic prefix for compact binary LAN-stack counter snapshot payloads (`"NLS1"`).
pub const LAN_STACK_COUNTERS_MAGIC: [u8; 4] = *b"NLS1";

/// Wire format version for `"NLS1"` LAN-stack counter snapshot payloads (`1`).
pub const LAN_STACK_COUNTERS_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLS1"` LAN-stack counter snapshot payload (`88`).
pub const LAN_STACK_COUNTERS_WIRE_LEN: usize = 88;

/// Four-byte magic prefix for compact binary LLDP neighbor-table summary payloads (`"NLL1"`).
pub const LAN_LLDP_SUMMARY_MAGIC: [u8; 4] = *b"NLL1";

/// Wire format version for `"NLL1"` LLDP neighbor-table summary payloads (`1`).
pub const LAN_LLDP_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLL1"` LLDP neighbor-table summary payload (`128`).
pub const LAN_LLDP_SUMMARY_WIRE_LEN: usize = 128;

/// Maximum inline byte length for Chassis ID and Port ID fields in [`LanLldpSummarySnapshot`]
/// (`32`).
pub const LAN_LLDP_SUMMARY_ID_MAX_LEN: usize = 32;

/// Flag bit indicating that an [`LldpNeighborTable`] is installed on the sender.
pub const LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that at least one active LLDP neighbor is populated in `latest_*` fields.
pub const LAN_LLDP_SUMMARY_FLAG_HAS_LATEST: u8 = 1 << 1;

/// Flag bit indicating that `latest_mgmt_ipv4` is present (`Some`).
pub const LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4: u8 = 1 << 2;

/// Bitmask of all defined `"NLL1"` flag bits.
const LAN_LLDP_SUMMARY_VALID_FLAGS: u8 = LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED
    | LAN_LLDP_SUMMARY_FLAG_HAS_LATEST
    | LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4;

/// Four-byte magic prefix for compact binary PTPv2/SNTP clock-sync summary payloads (`"NLT1"`).
pub const LAN_TIME_SYNC_SUMMARY_MAGIC: [u8; 4] = *b"NLT1";

/// Wire format version for `"NLT1"` clock-sync summary payloads (`1`).
pub const LAN_TIME_SYNC_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLT1"` clock-sync summary payload (`88`).
pub const LAN_TIME_SYNC_SUMMARY_WIRE_LEN: usize = 88;

/// Flag bit indicating that a [`PtpV2Client`] is installed on the sender.
pub const LAN_TIME_SYNC_FLAG_PTP_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that the installed [`PtpV2Client`] is currently locked.
pub const LAN_TIME_SYNC_FLAG_PTP_LOCKED: u8 = 1 << 1;

/// Flag bit indicating that at least one PTPv2 sample has been recorded.
pub const LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE: u8 = 1 << 2;

/// Flag bit indicating [`PtpTransport::UdpIpv4`] (unset for [`PtpTransport::Layer2`]).
pub const LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP: u8 = 1 << 3;

/// Flag bit indicating that the local SNTPv4 server responder is enabled.
pub const LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED: u8 = 1 << 4;

/// Flag bit indicating that a validated client SNTPv4 sync sample is held.
pub const LAN_TIME_SYNC_FLAG_SNTP_SYNCED: u8 = 1 << 5;

/// Bitmask of all defined `"NLT1"` flag bits (bits `0..=5`; bits `6..=7` must be zero).
const LAN_TIME_SYNC_VALID_FLAGS: u8 = LAN_TIME_SYNC_FLAG_PTP_ENABLED
    | LAN_TIME_SYNC_FLAG_PTP_LOCKED
    | LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE
    | LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP
    | LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED
    | LAN_TIME_SYNC_FLAG_SNTP_SYNCED;

/// Four-byte magic prefix for compact binary mDNS peer-table summary payloads (`"NLM1"`).
pub const LAN_MDNS_SUMMARY_MAGIC: [u8; 4] = *b"NLM1";

/// Wire format version for `"NLM1"` mDNS peer-table summary payloads (`1`).
pub const LAN_MDNS_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLM1"` mDNS peer-table summary payload (`128`).
pub const LAN_MDNS_SUMMARY_WIRE_LEN: usize = 128;

/// Maximum inline byte length for the DNS-SD service type string in [`LanMdnsSummarySnapshot`]
/// (`32`).
pub const LAN_MDNS_SUMMARY_SERVICE_MAX_LEN: usize = 32;

/// Maximum inline byte length for the latest peer hostname string in [`LanMdnsSummarySnapshot`]
/// (`48`).
pub const LAN_MDNS_SUMMARY_HOST_MAX_LEN: usize = 48;

/// Flag bit indicating that mDNS peer discovery is enabled on the sender.
pub const LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that an active peer is populated in the `latest_*` fields.
pub const LAN_MDNS_SUMMARY_FLAG_HAS_LATEST: u8 = 1 << 1;

/// Bitmask of all defined `"NLM1"` flag bits (bits `0..=1`; bits `2..=7` must be zero).
const LAN_MDNS_SUMMARY_VALID_FLAGS: u8 =
    LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED | LAN_MDNS_SUMMARY_FLAG_HAS_LATEST;

/// Four-byte magic prefix for compact binary ARP neighbor-table summary payloads (`"NLA1"`).
pub const LAN_ARP_SUMMARY_MAGIC: [u8; 4] = *b"NLA1";

/// Wire format version for `"NLA1"` ARP neighbor-table summary payloads (`1`).
pub const LAN_ARP_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLA1"` ARP neighbor-table summary payload (`48`).
pub const LAN_ARP_SUMMARY_WIRE_LEN: usize = 48;

/// Flag bit indicating that an [`ArpNeighborCache`] is enabled on the sender.
pub const LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that an active ARP neighbor is populated in the `latest_*` fields.
pub const LAN_ARP_SUMMARY_FLAG_HAS_LATEST: u8 = 1 << 1;

/// Flag bit indicating that the latest active ARP neighbor was learned from a gratuitous ARP frame.
pub const LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS: u8 = 1 << 2;

/// Bitmask of all defined `"NLA1"` flag bits (bits `0..=2`; bits `3..=7` must be zero).
const LAN_ARP_SUMMARY_VALID_FLAGS: u8 = LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED
    | LAN_ARP_SUMMARY_FLAG_HAS_LATEST
    | LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS;

/// Four-byte magic prefix for compact binary IGMPv2 multicast group summary payloads (`"NLI1"`).
pub const LAN_IGMP_SUMMARY_MAGIC: [u8; 4] = *b"NLI1";

/// Wire format version for `"NLI1"` IGMPv2 multicast group summary payloads (`1`).
pub const LAN_IGMP_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLI1"` IGMPv2 multicast group summary payload (`64`).
pub const LAN_IGMP_SUMMARY_WIRE_LEN: usize = 64;

/// Maximum number of inline joined multicast group addresses carried in [`LanIgmpSummarySnapshot`]
/// (`4`).
pub const LAN_IGMP_SUMMARY_MAX_GROUPS: usize = 4;

/// Flag bit indicating that an [`IgmpV2Client`] is installed on the sender.
pub const LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that more joined groups exist than fit in the 4 inline group slots.
pub const LAN_IGMP_SUMMARY_FLAG_TRUNCATED: u8 = 1 << 1;

/// Bitmask of all defined `"NLI1"` flag bits (bits `0..=1`; bits `2..=7` must be zero).
const LAN_IGMP_SUMMARY_VALID_FLAGS: u8 =
    LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED | LAN_IGMP_SUMMARY_FLAG_TRUNCATED;

/// Four-byte magic prefix for compact binary WoL / ACD / ACL security summary payloads (`"NLW1"`).
pub const LAN_SECU_SUMMARY_MAGIC: [u8; 4] = *b"NLW1";

/// Wire format version for `"NLW1"` security summary payloads (`1`).
pub const LAN_SECU_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLW1"` security summary payload (`64`).
pub const LAN_SECU_SUMMARY_WIRE_LEN: usize = 64;

/// Flag bit indicating that a [`WolDetector`] is installed on the sender.
pub const LAN_SECU_SUMMARY_FLAG_WOL_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that an [`AcdMonitor`] is installed on the sender.
pub const LAN_SECU_SUMMARY_FLAG_ACD_ENABLED: u8 = 1 << 1;

/// Flag bit indicating that a [`NetAclFilter`] is installed on the sender.
pub const LAN_SECU_SUMMARY_FLAG_ACL_ENABLED: u8 = 1 << 2;

/// Flag bit indicating that `acd_candidate_ip` is present (`Some`).
pub const LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP: u8 = 1 << 3;

/// Bitmask of all defined `"NLW1"` flag bits (bits `0..=3`; bits `4..=7` must be zero).
const LAN_SECU_SUMMARY_VALID_FLAGS: u8 = LAN_SECU_SUMMARY_FLAG_WOL_ENABLED
    | LAN_SECU_SUMMARY_FLAG_ACD_ENABLED
    | LAN_SECU_SUMMARY_FLAG_ACL_ENABLED
    | LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP;

/// Four-byte magic prefix for compact binary fleet-beacon TX/RX summary payloads (`"NLB1"`).
pub const LAN_BEACON_SUMMARY_MAGIC: [u8; 4] = *b"NLB1";

/// Wire format version for `"NLB1"` fleet-beacon TX/RX summary payloads (`1`).
pub const LAN_BEACON_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLB1"` fleet-beacon TX/RX summary payload (`64`).
pub const LAN_BEACON_SUMMARY_WIRE_LEN: usize = 64;

/// Flag bit indicating that a [`UdpBroadcastBeacon`] transmitter is installed on the sender.
pub const LAN_BEACON_SUMMARY_FLAG_TX_ENABLED: u8 = 1 << 0;

/// Flag bit indicating that a [`UdpBroadcastBeaconRx`] receiver is installed on the sender.
pub const LAN_BEACON_SUMMARY_FLAG_RX_ENABLED: u8 = 1 << 1;

/// Flag bit indicating that `rx_last_src_ip` carries a valid peer IPv4 address.
pub const LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER: u8 = 1 << 2;

/// Bitmask of all defined `"NLB1"` flag bits (bits `0..=2`; bits `3..=7` must be zero).
const LAN_BEACON_SUMMARY_VALID_FLAGS: u8 = LAN_BEACON_SUMMARY_FLAG_TX_ENABLED
    | LAN_BEACON_SUMMARY_FLAG_RX_ENABLED
    | LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER;

/// Four-byte magic prefix for compact binary DHCPv4 / Auto-IP lease summary payloads (`"NLD1"`).
pub const LAN_DHCP_SUMMARY_MAGIC: [u8; 4] = *b"NLD1";

/// Wire format version for `"NLD1"` DHCPv4 / Auto-IP lease summary payloads (`1`).
pub const LAN_DHCP_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLD1"` DHCPv4 / Auto-IP lease summary payload (`64`).
pub const LAN_DHCP_SUMMARY_WIRE_LEN: usize = 64;

/// Flag bit indicating that the link carrier is up.
pub const LAN_DHCP_SUMMARY_FLAG_LINK_UP: u8 = 1 << 0;

/// Flag bit indicating that `active_ip` carries a valid non-zero IPv4 address.
pub const LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP: u8 = 1 << 1;

/// Flag bit indicating that `gateway` carries a valid non-zero IPv4 address.
pub const LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY: u8 = 1 << 2;

/// Flag bit indicating that `dns` carries a valid non-zero IPv4 address.
pub const LAN_DHCP_SUMMARY_FLAG_HAS_DNS: u8 = 1 << 3;

/// Flag bit indicating that an active DHCPv4 lease (`lease_secs > 0`) is populated.
pub const LAN_DHCP_SUMMARY_FLAG_HAS_LEASE: u8 = 1 << 4;

/// Bitmask of all defined `"NLD1"` flag bits (bits `0..=4`; bits `5..=7` must be zero).
const LAN_DHCP_SUMMARY_VALID_FLAGS: u8 = LAN_DHCP_SUMMARY_FLAG_LINK_UP
    | LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP
    | LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY
    | LAN_DHCP_SUMMARY_FLAG_HAS_DNS
    | LAN_DHCP_SUMMARY_FLAG_HAS_LEASE;

/// Four-byte magic prefix for compact binary unified node health summary payloads (`"NLSU"`).
pub const LAN_FULL_SUMMARY_MAGIC: [u8; 4] = *b"NLSU";

/// Wire format version for `"NLSU"` unified node health summary payloads (`1`).
pub const LAN_FULL_SUMMARY_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLSU"` unified node health summary payload (`64`).
pub const LAN_FULL_SUMMARY_WIRE_LEN: usize = 64;

/// Flag bit indicating that the link carrier is up.
pub const LAN_FULL_SUMMARY_FLAG_LINK_UP: u8 = 1 << 0;

/// Flag bit indicating that graceful stack shutdown is in progress.
pub const LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN: u8 = 1 << 1;

/// Flag bit indicating that `active_ip` carries a valid non-zero IPv4 address.
pub const LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP: u8 = 1 << 2;

/// Flag bit indicating that the PTPv2 slave clock is locked.
pub const LAN_FULL_SUMMARY_FLAG_PTP_LOCKED: u8 = 1 << 3;

/// Flag bit indicating that RFC 5227 ACD is currently in conflict retreat.
pub const LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED: u8 = 1 << 4;

/// Bitmask of all defined `"NLSU"` flag bits (bits `0..=4`; bits `5..=7` must be zero).
const LAN_FULL_SUMMARY_VALID_FLAGS: u8 = LAN_FULL_SUMMARY_FLAG_LINK_UP
    | LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN
    | LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP
    | LAN_FULL_SUMMARY_FLAG_PTP_LOCKED
    | LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED;

/// Subsystem health bit indicating that the link carrier is up.
pub const LAN_FULL_HEALTH_LINK: u32 = 1 << 0;

/// Subsystem health bit indicating that IPv4 addressing has an active address.
pub const LAN_FULL_HEALTH_DHCP: u32 = 1 << 1;

/// Subsystem health bit indicating that ARP is active on an up link.
pub const LAN_FULL_HEALTH_ARP: u32 = 1 << 2;

/// Subsystem health bit indicating that fleet peer tracking is enabled with no faulted peers.
pub const LAN_FULL_HEALTH_PEERS: u32 = 1 << 3;

/// Subsystem health bit indicating that PTPv2 is locked or SNTP time sync is active.
pub const LAN_FULL_HEALTH_TIME: u32 = 1 << 4;

/// Subsystem health bit indicating that mDNS discovery is active and not shutting down.
pub const LAN_FULL_HEALTH_MDNS: u32 = 1 << 5;

/// Subsystem health bit indicating that IGMPv2 multicast management is enabled.
pub const LAN_FULL_HEALTH_IGMP: u32 = 1 << 6;

/// Subsystem health bit indicating that WoL, ACD, or ACL is active without an ACD conflict.
pub const LAN_FULL_HEALTH_SECURITY: u32 = 1 << 7;

/// Subsystem health bit indicating that fleet beacon TX or RX is enabled.
pub const LAN_FULL_HEALTH_BEACON: u32 = 1 << 8;

/// Subsystem health bit indicating that LLDP TX or RX is enabled.
pub const LAN_FULL_HEALTH_LLDP: u32 = 1 << 9;

/// Subsystem health bit indicating that the UDP diagnostic responder is enabled.
pub const LAN_FULL_HEALTH_UDP_DIAG: u32 = 1 << 10;

/// Bitmask of all defined `"NLSU"` subsystem health bits (bits `0..=10`; bits `11..=31` must be
/// zero).
const LAN_FULL_HEALTH_VALID_MASK: u32 = (1u32 << 11) - 1;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"PONG"` reply frame (`46`).
pub const UDP_DIAG_PING_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + 4;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLH1"` health reply frame (`106`).
pub const UDP_DIAG_HEALTH_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_HEALTH_BEACON_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLP1"` fleet-peer reply frame
/// (`90`).
pub const UDP_DIAG_PEER_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_FLEET_PEERS_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLS1"` LAN-stack counters reply
/// frame (`130`).
pub const UDP_DIAG_STAT_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_STACK_COUNTERS_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLL1"` LLDP neighbor-table summary
/// reply frame (`170`).
pub const UDP_DIAG_LLDP_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_LLDP_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLT1"` clock-sync summary reply
/// frame (`130`).
pub const UDP_DIAG_TIME_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_TIME_SYNC_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLM1"` mDNS peer-table summary
/// reply frame (`170`).
pub const UDP_DIAG_MDNS_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_MDNS_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLA1"` ARP neighbor-table summary
/// reply frame (`90`).
pub const UDP_DIAG_ARPS_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_ARP_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLI1"` IGMPv2 multicast group
/// summary reply frame (`106`).
pub const UDP_DIAG_IGMP_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_IGMP_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLW1"` WoL / ACD / ACL security
/// summary reply frame (`106`).
pub const UDP_DIAG_SECU_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_SECU_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLB1"` fleet-beacon TX/RX summary
/// reply frame (`106`).
pub const UDP_DIAG_BEAC_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_BEACON_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLD1"` DHCPv4 / Auto-IP lease
/// summary reply frame (`106`).
pub const UDP_DIAG_DHCP_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_DHCP_SUMMARY_WIRE_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLSU"` unified node health summary
/// reply frame (`106`).
pub const UDP_DIAG_SUMM_REPLY_FRAME_LEN: usize =
    ETH_IPV4_UDP_HEADER_LEN + LAN_FULL_SUMMARY_WIRE_LEN;

/// Mask covering the IPv4 More Fragments (MF) bit and 13-bit fragment offset field.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Decoded 48-byte `"NLP1"` compact binary LAN fleet-peer summary payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanFleetPeersWire {
    /// `true` when the sender has an active peer health tracker installed.
    pub tracker_enabled: bool,
    /// Sender-side monotonic timestamp in milliseconds at which `summary` was sampled.
    pub now_ms: u32,
    /// Aggregated fleet health summary across tracked non-expired peers.
    pub summary: LanHealthFleetSummary,
}

/// Encodes `summary` into a fixed 48-byte little-endian `"NLP1"` fleet-peer summary payload with a
/// trailing Castagnoli CRC-32C checksum over `out[0..44]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_FLEET_PEERS_WIRE_LEN`, or
/// `Ok(LAN_FLEET_PEERS_WIRE_LEN)` on success.
pub fn encode_lan_fleet_peers(
    summary: &LanHealthFleetSummary,
    now_ms: u32,
    tracker_enabled: bool,
    out: &mut [u8],
) -> Result<usize> {
    if out.len() < LAN_FLEET_PEERS_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let flags = if tracker_enabled {
        LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED
    } else {
        0
    };

    out[0..4].copy_from_slice(&LAN_FLEET_PEERS_MAGIC);
    out[4] = LAN_FLEET_PEERS_VERSION;
    out[5] = flags;
    out[6..8].copy_from_slice(&summary.total_peers.to_le_bytes());
    out[8..10].copy_from_slice(&summary.ready_peers.to_le_bytes());
    out[10..12].copy_from_slice(&summary.degraded_peers.to_le_bytes());
    out[12..14].copy_from_slice(&summary.faulted_peers.to_le_bytes());
    out[14..16].copy_from_slice(&summary.stale_peers.to_le_bytes());
    out[16..18].copy_from_slice(&summary.ptp_locked_peers.to_le_bytes());
    out[18] = 0;
    out[19] = 0;
    out[20..24].copy_from_slice(&summary.total_acd_conflicts.to_le_bytes());
    out[24..28].copy_from_slice(&summary.total_acl_denied.to_le_bytes());
    out[28..32].copy_from_slice(&summary.total_malformed_frames.to_le_bytes());
    out[32..40].copy_from_slice(&summary.max_abs_ptp_offset_us.to_le_bytes());
    out[40..44].copy_from_slice(&now_ms.to_le_bytes());

    let checksum = crc32c(&out[..44]);
    out[44..48].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_FLEET_PEERS_WIRE_LEN)
}

/// Decodes and validates an untrusted 48-byte `"NLP1"` LAN fleet-peer summary payload fail-closed.
///
/// Rejects wrong lengths, unknown magic or version, non-zero reserved flag bits, non-zero reserved
/// padding bytes, or Castagnoli CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_fleet_peers(data: &[u8]) -> Result<LanFleetPeersWire> {
    if data.len() != LAN_FLEET_PEERS_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[0..4] != LAN_FLEET_PEERS_MAGIC || data[4] != LAN_FLEET_PEERS_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = data[5];
    if (flags & !LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[18] != 0 || data[19] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([data[44], data[45], data[46], data[47]]);
    if crc32c(&data[..44]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let summary = LanHealthFleetSummary {
        total_peers: u16::from_le_bytes([data[6], data[7]]),
        ready_peers: u16::from_le_bytes([data[8], data[9]]),
        degraded_peers: u16::from_le_bytes([data[10], data[11]]),
        faulted_peers: u16::from_le_bytes([data[12], data[13]]),
        stale_peers: u16::from_le_bytes([data[14], data[15]]),
        ptp_locked_peers: u16::from_le_bytes([data[16], data[17]]),
        total_acd_conflicts: u32::from_le_bytes([data[20], data[21], data[22], data[23]]),
        total_acl_denied: u32::from_le_bytes([data[24], data[25], data[26], data[27]]),
        total_malformed_frames: u32::from_le_bytes([data[28], data[29], data[30], data[31]]),
        max_abs_ptp_offset_us: u64::from_le_bytes([
            data[32], data[33], data[34], data[35], data[36], data[37], data[38], data[39],
        ]),
    };
    let now_ms = u32::from_le_bytes([data[40], data[41], data[42], data[43]]);

    Ok(LanFleetPeersWire {
        tracker_enabled: (flags & LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED) != 0,
        now_ms,
        summary,
    })
}

/// Point-in-time `Copy` snapshot of cumulative protocol counters and live peer gauges across
/// [`crate::LanServiceStack`], serialized into the fixed 88-byte `"NLS1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LanStackCountersSnapshot {
    /// Bitmask of active `LAN_SUBSYSTEM_*` flags installed on the stack.
    pub active_subsystems: u16,
    /// Sender-side monotonic timestamp in milliseconds when this snapshot was captured.
    pub now_ms: u32,
    /// Cumulative carrier transitions (`up_transitions + down_transitions`).
    pub link_flaps: u32,
    /// Total ARP reply frames emitted by the link responder.
    pub arp_replies_sent: u32,
    /// Total ICMPv4 Echo Reply frames emitted by the link responder.
    pub icmp_echo_replies_sent: u32,
    /// Total SNTPv4 server reply frames emitted by the link responder.
    pub sntp_replies_sent: u32,
    /// Number of active (non-expired) discovered mDNS peers at `now_ms`.
    pub mdns_active_peers: u32,
    /// Number of active (non-expired) ARP neighbors at `now_ms`.
    pub arp_active_neighbors: u32,
    /// Total IGMPv2 Membership Report and Leave Group frames emitted.
    pub igmp_frames_sent: u32,
    /// Total IEEE 802.1AB LLDP frames transmitted (including shutdown LLDPDUs).
    pub lldp_frames_sent: u32,
    /// Total valid IEEE 802.1AB LLDP frames accepted by the neighbor table.
    pub lldp_frames_accepted: u32,
    /// Total Wake-on-LAN magic packets matched by the WoL detector.
    pub wol_wakes_matched: u32,
    /// Total RFC 5227 IPv4 address conflicts detected.
    pub acd_conflicts_detected: u32,
    /// Total IEEE 1588v2 PTPv2 clock sample updates recorded.
    pub ptp_clock_updates: u32,
    /// Total periodic UDP broadcast/multicast beacon frames emitted.
    pub beacon_tx_frames: u32,
    /// Total UDP beacon frames accepted by the beacon receiver.
    pub beacon_rx_accepted: u32,
    /// Total Ethernet frames evaluated by the fail-closed ACL filter.
    pub acl_inspected: u32,
    /// Total Ethernet frames denied by the fail-closed ACL filter.
    pub acl_denied: u32,
    /// Total UDP diagnostic replies emitted by [`UdpDiagResponder`].
    pub diag_replies_sent: u32,
    /// Saturating sum of malformed frame counters across active subsystems.
    pub malformed_frames: u32,
}

impl LanStackCountersSnapshot {
    /// Returns a zeroed LAN-stack counter snapshot usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            active_subsystems: 0,
            now_ms: 0,
            link_flaps: 0,
            arp_replies_sent: 0,
            icmp_echo_replies_sent: 0,
            sntp_replies_sent: 0,
            mdns_active_peers: 0,
            arp_active_neighbors: 0,
            igmp_frames_sent: 0,
            lldp_frames_sent: 0,
            lldp_frames_accepted: 0,
            wol_wakes_matched: 0,
            acd_conflicts_detected: 0,
            ptp_clock_updates: 0,
            beacon_tx_frames: 0,
            beacon_rx_accepted: 0,
            acl_inspected: 0,
            acl_denied: 0,
            diag_replies_sent: 0,
            malformed_frames: 0,
        }
    }
}

/// Encodes `counters` into a fixed 88-byte little-endian `"NLS1"` payload with a trailing
/// Castagnoli CRC-32C checksum over `out[0..84]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_STACK_COUNTERS_WIRE_LEN`, or
/// `Ok(LAN_STACK_COUNTERS_WIRE_LEN)` on success.
pub fn encode_lan_stack_counters(
    counters: &LanStackCountersSnapshot,
    out: &mut [u8],
) -> Result<usize> {
    if out.len() < LAN_STACK_COUNTERS_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    out[0..4].copy_from_slice(&LAN_STACK_COUNTERS_MAGIC);
    out[4] = LAN_STACK_COUNTERS_VERSION;
    out[5] = 0;
    out[6..8].copy_from_slice(&counters.active_subsystems.to_le_bytes());
    out[8..12].copy_from_slice(&counters.now_ms.to_le_bytes());
    out[12..16].copy_from_slice(&counters.link_flaps.to_le_bytes());
    out[16..20].copy_from_slice(&counters.arp_replies_sent.to_le_bytes());
    out[20..24].copy_from_slice(&counters.icmp_echo_replies_sent.to_le_bytes());
    out[24..28].copy_from_slice(&counters.sntp_replies_sent.to_le_bytes());
    out[28..32].copy_from_slice(&counters.mdns_active_peers.to_le_bytes());
    out[32..36].copy_from_slice(&counters.arp_active_neighbors.to_le_bytes());
    out[36..40].copy_from_slice(&counters.igmp_frames_sent.to_le_bytes());
    out[40..44].copy_from_slice(&counters.lldp_frames_sent.to_le_bytes());
    out[44..48].copy_from_slice(&counters.lldp_frames_accepted.to_le_bytes());
    out[48..52].copy_from_slice(&counters.wol_wakes_matched.to_le_bytes());
    out[52..56].copy_from_slice(&counters.acd_conflicts_detected.to_le_bytes());
    out[56..60].copy_from_slice(&counters.ptp_clock_updates.to_le_bytes());
    out[60..64].copy_from_slice(&counters.beacon_tx_frames.to_le_bytes());
    out[64..68].copy_from_slice(&counters.beacon_rx_accepted.to_le_bytes());
    out[68..72].copy_from_slice(&counters.acl_inspected.to_le_bytes());
    out[72..76].copy_from_slice(&counters.acl_denied.to_le_bytes());
    out[76..80].copy_from_slice(&counters.diag_replies_sent.to_le_bytes());
    out[80..84].copy_from_slice(&counters.malformed_frames.to_le_bytes());

    let checksum = crc32c(&out[..84]);
    out[84..88].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_STACK_COUNTERS_WIRE_LEN)
}

/// Decodes and validates an untrusted 88-byte `"NLS1"` LAN-stack counter snapshot payload
/// fail-closed.
///
/// Rejects wrong lengths, unknown magic or version, non-zero reserved byte `[5]`, or Castagnoli
/// CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_stack_counters(data: &[u8]) -> Result<LanStackCountersSnapshot> {
    if data.len() != LAN_STACK_COUNTERS_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[0..4] != LAN_STACK_COUNTERS_MAGIC || data[4] != LAN_STACK_COUNTERS_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[5] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([data[84], data[85], data[86], data[87]]);
    if crc32c(&data[..84]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    Ok(LanStackCountersSnapshot {
        active_subsystems: u16::from_le_bytes([data[6], data[7]]),
        now_ms: u32::from_le_bytes([data[8], data[9], data[10], data[11]]),
        link_flaps: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
        arp_replies_sent: u32::from_le_bytes([data[16], data[17], data[18], data[19]]),
        icmp_echo_replies_sent: u32::from_le_bytes([data[20], data[21], data[22], data[23]]),
        sntp_replies_sent: u32::from_le_bytes([data[24], data[25], data[26], data[27]]),
        mdns_active_peers: u32::from_le_bytes([data[28], data[29], data[30], data[31]]),
        arp_active_neighbors: u32::from_le_bytes([data[32], data[33], data[34], data[35]]),
        igmp_frames_sent: u32::from_le_bytes([data[36], data[37], data[38], data[39]]),
        lldp_frames_sent: u32::from_le_bytes([data[40], data[41], data[42], data[43]]),
        lldp_frames_accepted: u32::from_le_bytes([data[44], data[45], data[46], data[47]]),
        wol_wakes_matched: u32::from_le_bytes([data[48], data[49], data[50], data[51]]),
        acd_conflicts_detected: u32::from_le_bytes([data[52], data[53], data[54], data[55]]),
        ptp_clock_updates: u32::from_le_bytes([data[56], data[57], data[58], data[59]]),
        beacon_tx_frames: u32::from_le_bytes([data[60], data[61], data[62], data[63]]),
        beacon_rx_accepted: u32::from_le_bytes([data[64], data[65], data[66], data[67]]),
        acl_inspected: u32::from_le_bytes([data[68], data[69], data[70], data[71]]),
        acl_denied: u32::from_le_bytes([data[72], data[73], data[74], data[75]]),
        diag_replies_sent: u32::from_le_bytes([data[76], data[77], data[78], data[79]]),
        malformed_frames: u32::from_le_bytes([data[80], data[81], data[82], data[83]]),
    })
}

/// Point-in-time `Copy` summary of IEEE 802.1AB LLDP neighbor table state and the most recently
/// heard active neighbor, serialized into the fixed 128-byte `"NLL1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LanLldpSummarySnapshot {
    /// `true` when an [`LldpNeighborTable`] is installed on the sender.
    pub table_enabled: bool,
    /// `true` when at least one non-expired neighbor is present and populated in `latest_*`.
    pub has_latest: bool,
    /// Count of non-expired neighbors at [`Self::now_ms`].
    pub active_neighbors: u16,
    /// Fixed slot capacity of the sender's [`LldpNeighborTable`].
    pub table_capacity: u16,
    /// Advertised TTL in seconds of the most recently heard active neighbor (`0` if none).
    pub latest_ttl_secs: u16,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Total valid LLDP frames accepted by the neighbor table.
    pub frames_accepted: u32,
    /// Total malformed LLDP frames rejected by the neighbor table.
    pub frames_rejected: u32,
    /// Total new neighbors inserted into the neighbor table.
    pub neighbors_added: u32,
    /// Total neighbors removed after TTL expiration.
    pub neighbors_expired: u32,
    /// Total neighbors evicted due to table capacity or `TTL = 0` shutdown LLDPDUs.
    pub neighbors_evicted: u32,
    /// Remaining TTL in milliseconds of the most recently heard active neighbor (`0` if none).
    pub latest_remaining_ttl_ms: u32,
    /// Monotonic millisecond timestamp when the most recently heard active neighbor was seen.
    pub latest_last_seen_ms: u32,
    /// Source Ethernet MAC address of the most recently heard active neighbor.
    pub latest_src_mac: MacAddr,
    /// Optional IPv4 management address advertised by the most recently heard active neighbor.
    pub latest_mgmt_ipv4: Option<Ipv4Addr>,
    /// Chassis ID subtype of the most recently heard active neighbor.
    pub latest_chassis_subtype: u8,
    /// Chassis ID bytes of the most recently heard active neighbor, zero-padded to 32 bytes.
    pub latest_chassis_id: [u8; LAN_LLDP_SUMMARY_ID_MAX_LEN],
    /// Valid prefix length in bytes of [`Self::latest_chassis_id`] (`0..=32`).
    pub latest_chassis_len: u8,
    /// Port ID subtype of the most recently heard active neighbor.
    pub latest_port_subtype: u8,
    /// Port ID bytes of the most recently heard active neighbor, zero-padded to 32 bytes.
    pub latest_port_id: [u8; LAN_LLDP_SUMMARY_ID_MAX_LEN],
    /// Valid prefix length in bytes of [`Self::latest_port_id`] (`0..=32`).
    pub latest_port_len: u8,
}

impl LanLldpSummarySnapshot {
    /// Returns a zeroed LLDP neighbor-table summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            table_enabled: false,
            has_latest: false,
            active_neighbors: 0,
            table_capacity: 0,
            latest_ttl_secs: 0,
            now_ms: 0,
            frames_accepted: 0,
            frames_rejected: 0,
            neighbors_added: 0,
            neighbors_expired: 0,
            neighbors_evicted: 0,
            latest_remaining_ttl_ms: 0,
            latest_last_seen_ms: 0,
            latest_src_mac: MacAddr::ZERO,
            latest_mgmt_ipv4: None,
            latest_chassis_subtype: 0,
            latest_chassis_id: [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN],
            latest_chassis_len: 0,
            latest_port_subtype: 0,
            latest_port_id: [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN],
            latest_port_len: 0,
        }
    }

    /// Captures a deterministic summary of `table` at wrap-safe monotonic time `now_ms` without
    /// allocating.
    ///
    /// Selects the non-expired neighbor with the smallest `now_ms.wrapping_sub(last_seen_ms)`
    /// (breaking ties by iteration order) and copies up to [`LAN_LLDP_SUMMARY_ID_MAX_LEN`] (`32`)
    /// bytes of its Chassis ID and Port ID, zero-padded.
    pub fn from_table<const MAX_NEIGHBORS: usize>(
        table: &LldpNeighborTable<MAX_NEIGHBORS>,
        now_ms: u32,
    ) -> Self {
        let stats = table.stats();
        let mut snap = Self {
            table_enabled: true,
            table_capacity: u16::try_from(table.capacity()).unwrap_or(u16::MAX),
            now_ms,
            frames_accepted: stats.frames_accepted,
            frames_rejected: stats.frames_rejected,
            neighbors_added: stats.neighbors_added,
            neighbors_expired: stats.neighbors_expired,
            neighbors_evicted: stats
                .neighbors_evicted_capacity
                .saturating_add(stats.neighbors_evicted_shutdown),
            ..Self::zero()
        };

        let mut active_count = 0usize;
        let mut latest: Option<(&LldpNeighbor, u32)> = None;
        for neighbor in table.iter(now_ms) {
            active_count += 1;
            let age_ms = now_ms.wrapping_sub(neighbor.last_seen_ms());
            match latest {
                None => latest = Some((neighbor, age_ms)),
                Some((_, best_age)) if age_ms < best_age => latest = Some((neighbor, age_ms)),
                _ => {}
            }
        }
        snap.active_neighbors = u16::try_from(active_count).unwrap_or(u16::MAX);

        if let Some((neighbor, _)) = latest {
            snap.has_latest = true;
            snap.latest_ttl_secs = neighbor.ttl_secs();
            snap.latest_remaining_ttl_ms = neighbor.remaining_ttl_ms(now_ms);
            snap.latest_last_seen_ms = neighbor.last_seen_ms();
            snap.latest_src_mac = neighbor.src_mac();
            snap.latest_mgmt_ipv4 = neighbor.mgmt_ipv4();
            snap.latest_chassis_subtype = neighbor.chassis_id_subtype();

            let src_chassis = neighbor.chassis_id();
            let chassis_len = src_chassis.len().min(LAN_LLDP_SUMMARY_ID_MAX_LEN);
            snap.latest_chassis_id[..chassis_len].copy_from_slice(&src_chassis[..chassis_len]);
            snap.latest_chassis_len = chassis_len as u8;

            snap.latest_port_subtype = neighbor.port_id_subtype();
            let src_port = neighbor.port_id();
            let port_len = src_port.len().min(LAN_LLDP_SUMMARY_ID_MAX_LEN);
            snap.latest_port_id[..port_len].copy_from_slice(&src_port[..port_len]);
            snap.latest_port_len = port_len as u8;
        }

        snap
    }

    /// Returns the valid prefix slice of [`Self::latest_chassis_id`], clamped to
    /// [`LAN_LLDP_SUMMARY_ID_MAX_LEN`].
    pub fn latest_chassis_id_bytes(&self) -> &[u8] {
        let len = (self.latest_chassis_len as usize).min(LAN_LLDP_SUMMARY_ID_MAX_LEN);
        &self.latest_chassis_id[..len]
    }

    /// Returns the valid prefix slice of [`Self::latest_port_id`], clamped to
    /// [`LAN_LLDP_SUMMARY_ID_MAX_LEN`].
    pub fn latest_port_id_bytes(&self) -> &[u8] {
        let len = (self.latest_port_len as usize).min(LAN_LLDP_SUMMARY_ID_MAX_LEN);
        &self.latest_port_id[..len]
    }
}

/// Encodes `summary` into a fixed 128-byte little-endian `"NLL1"` LLDP neighbor-table summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..124]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_LLDP_SUMMARY_WIRE_LEN`, or
/// `Ok(LAN_LLDP_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_lldp_summary(summary: &LanLldpSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_LLDP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let mut flags = 0u8;
    if summary.table_enabled {
        flags |= LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED;
    }
    if summary.has_latest {
        flags |= LAN_LLDP_SUMMARY_FLAG_HAS_LATEST;
    }
    let mgmt_octets = match summary.latest_mgmt_ipv4 {
        Some(ip) => {
            flags |= LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4;
            ip.octets()
        }
        None => [0u8; 4],
    };

    let chassis_len = (summary.latest_chassis_len as usize).min(LAN_LLDP_SUMMARY_ID_MAX_LEN);
    let port_len = (summary.latest_port_len as usize).min(LAN_LLDP_SUMMARY_ID_MAX_LEN);

    out[0..4].copy_from_slice(&LAN_LLDP_SUMMARY_MAGIC);
    out[4] = LAN_LLDP_SUMMARY_VERSION;
    out[5] = flags;
    out[6..8].copy_from_slice(&summary.active_neighbors.to_le_bytes());
    out[8..10].copy_from_slice(&summary.table_capacity.to_le_bytes());
    out[10..12].copy_from_slice(&summary.latest_ttl_secs.to_le_bytes());
    out[12..16].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[16..20].copy_from_slice(&summary.frames_accepted.to_le_bytes());
    out[20..24].copy_from_slice(&summary.frames_rejected.to_le_bytes());
    out[24..28].copy_from_slice(&summary.neighbors_expired.to_le_bytes());
    out[28..32].copy_from_slice(&summary.neighbors_evicted.to_le_bytes());
    out[32..36].copy_from_slice(&summary.latest_remaining_ttl_ms.to_le_bytes());
    out[36..42].copy_from_slice(&summary.latest_src_mac.octets());
    out[42] = summary.latest_chassis_subtype;
    out[43] = chassis_len as u8;
    out[44] = summary.latest_port_subtype;
    out[45] = port_len as u8;
    out[46] = 0;
    out[47] = 0;
    out[48..52].copy_from_slice(&mgmt_octets);
    out[52..52 + chassis_len].copy_from_slice(&summary.latest_chassis_id[..chassis_len]);
    out[52 + chassis_len..84].fill(0);
    out[84..84 + port_len].copy_from_slice(&summary.latest_port_id[..port_len]);
    out[84 + port_len..116].fill(0);
    out[116..120].copy_from_slice(&summary.latest_last_seen_ms.to_le_bytes());
    out[120..124].copy_from_slice(&summary.neighbors_added.to_le_bytes());

    let checksum = crc32c(&out[..124]);
    out[124..128].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_LLDP_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 128-byte `"NLL1"` LLDP neighbor-table summary payload
/// fail-closed.
///
/// Rejects wrong lengths, unknown magic or version, non-zero reserved flag bits, non-zero reserved
/// bytes `[46..48]`, ID lengths exceeding [`LAN_LLDP_SUMMARY_ID_MAX_LEN`] (`32`), or Castagnoli
/// CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_lldp_summary(data: &[u8]) -> Result<LanLldpSummarySnapshot> {
    if data.len() != LAN_LLDP_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[0..4] != LAN_LLDP_SUMMARY_MAGIC || data[4] != LAN_LLDP_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = data[5];
    if (flags & !LAN_LLDP_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if data[46] != 0 || data[47] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let chassis_len = data[43] as usize;
    let port_len = data[45] as usize;
    if chassis_len > LAN_LLDP_SUMMARY_ID_MAX_LEN || port_len > LAN_LLDP_SUMMARY_ID_MAX_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([data[124], data[125], data[126], data[127]]);
    if crc32c(&data[..124]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let latest_mgmt_ipv4 = if (flags & LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4) != 0 {
        Some(Ipv4Addr::new(data[48], data[49], data[50], data[51]))
    } else {
        None
    };

    let mut latest_chassis_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
    latest_chassis_id[..chassis_len].copy_from_slice(&data[52..52 + chassis_len]);

    let mut latest_port_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
    latest_port_id[..port_len].copy_from_slice(&data[84..84 + port_len]);

    Ok(LanLldpSummarySnapshot {
        table_enabled: (flags & LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED) != 0,
        has_latest: (flags & LAN_LLDP_SUMMARY_FLAG_HAS_LATEST) != 0,
        active_neighbors: u16::from_le_bytes([data[6], data[7]]),
        table_capacity: u16::from_le_bytes([data[8], data[9]]),
        latest_ttl_secs: u16::from_le_bytes([data[10], data[11]]),
        now_ms: u32::from_le_bytes([data[12], data[13], data[14], data[15]]),
        frames_accepted: u32::from_le_bytes([data[16], data[17], data[18], data[19]]),
        frames_rejected: u32::from_le_bytes([data[20], data[21], data[22], data[23]]),
        neighbors_added: u32::from_le_bytes([data[120], data[121], data[122], data[123]]),
        neighbors_expired: u32::from_le_bytes([data[24], data[25], data[26], data[27]]),
        neighbors_evicted: u32::from_le_bytes([data[28], data[29], data[30], data[31]]),
        latest_remaining_ttl_ms: u32::from_le_bytes([data[32], data[33], data[34], data[35]]),
        latest_last_seen_ms: u32::from_le_bytes([data[116], data[117], data[118], data[119]]),
        latest_src_mac: MacAddr::new([data[36], data[37], data[38], data[39], data[40], data[41]]),
        latest_mgmt_ipv4,
        latest_chassis_subtype: data[42],
        latest_chassis_id,
        latest_chassis_len: chassis_len as u8,
        latest_port_subtype: data[44],
        latest_port_id,
        latest_port_len: port_len as u8,
    })
}

/// Synchronization state of the IEEE 1588v2 PTPv2 slave clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PtpSyncState {
    /// No PTPv2 client is installed.
    #[default]
    Disabled = 0,
    /// PTPv2 client is installed and awaiting its first completed sync sample.
    Listening = 1,
    /// PTPv2 client has a sample and is within its sync lock timeout.
    Locked = 2,
    /// PTPv2 client has a prior sample, but the sync lock timeout has elapsed.
    Holdover = 3,
}

impl PtpSyncState {
    /// Decodes a wire `u8` state byte into a [`PtpSyncState`].
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Disabled),
            1 => Some(Self::Listening),
            2 => Some(Self::Locked),
            3 => Some(Self::Holdover),
            _ => None,
        }
    }

    /// Returns the wire `u8` encoding of this state.
    pub const fn to_u8(self) -> u8 {
        self as u8
    }
}

/// Point-in-time `Copy` summary of IEEE 1588v2 PTPv2 and SNTPv4 clock synchronization state,
/// serialized into the fixed 88-byte `"NLT1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanTimeSyncSummarySnapshot {
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// `true` when a [`PtpV2Client`] is installed on the sender.
    pub ptp_enabled: bool,
    /// `true` when the installed [`PtpV2Client`] is locked at [`Self::now_ms`].
    pub ptp_locked: bool,
    /// `true` when at least one PTPv2 sample has been recorded.
    pub ptp_has_sample: bool,
    /// Configured PTPv2 transport ([`PtpTransport::Layer2`] or [`PtpTransport::UdpIpv4`]).
    pub ptp_transport: PtpTransport,
    /// Derived PTPv2 synchronization state.
    pub ptp_state: PtpSyncState,
    /// Configured IEEE 1588v2 domain number.
    pub ptp_domain: u8,
    /// Grandmaster `stepsRemoved` hop count reported for the active PTPv2 master.
    pub ptp_steps_removed: u16,
    /// Grandmaster 8-byte IEEE EUI-64 clock identity (`[0; 8]` when no sample exists).
    pub ptp_gm_clock_id: [u8; 8],
    /// Grandmaster 16-bit port number (`0` when no sample exists).
    pub ptp_gm_port_number: u16,
    /// Latest instantaneous PTPv2 `offsetFromMaster` in nanoseconds (`0` when no sample exists).
    pub ptp_offset_ns: i64,
    /// Latest instantaneous PTPv2 `meanPathDelay` in nanoseconds (`0` when no sample exists).
    pub ptp_mean_path_delay_ns: i64,
    /// Latest exponentially smoothed PTPv2 clock offset in nanoseconds (`0` when no sample exists).
    pub ptp_smoothed_offset_ns: i64,
    /// Total PTPv2 clock sample updates recorded.
    pub ptp_clock_updates: u32,
    /// Monotonic millisecond timestamp of the latest PTPv2 sample (`0` when no sample exists).
    pub ptp_last_update_ms: u32,
    /// `true` when the local SNTPv4 server responder is enabled.
    pub sntp_server_enabled: bool,
    /// `true` when a validated SNTPv4 client sync sample is held.
    pub sntp_synced: bool,
    /// Active SNTPv4 stratum (`1..=15` when synced or server stratum; `0` when unspecified).
    pub sntp_stratum: u8,
    /// Monotonic millisecond timestamp of the latest validated SNTPv4 client sync (`0` if none).
    pub sntp_last_sync_ms: u32,
    /// Signed clock offset in microseconds from the latest SNTPv4 client sync (`0` if none).
    pub sntp_offset_us: i64,
    /// Round-trip delay in microseconds from the latest SNTPv4 client sync, clamped to `u32::MAX`.
    pub sntp_rtt_us: u32,
    /// Total SNTPv4 server reply frames emitted by the local responder.
    pub sntp_replies_sent: u32,
    /// IPv4 address of the SNTPv4 server from the latest client sync (`0.0.0.0` if none).
    pub sntp_server_ip: Ipv4Addr,
}

impl Default for LanTimeSyncSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanTimeSyncSummarySnapshot {
    /// Returns a zeroed clock-sync summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            now_ms: 0,
            ptp_enabled: false,
            ptp_locked: false,
            ptp_has_sample: false,
            ptp_transport: PtpTransport::Layer2,
            ptp_state: PtpSyncState::Disabled,
            ptp_domain: 0,
            ptp_steps_removed: 0,
            ptp_gm_clock_id: [0u8; 8],
            ptp_gm_port_number: 0,
            ptp_offset_ns: 0,
            ptp_mean_path_delay_ns: 0,
            ptp_smoothed_offset_ns: 0,
            ptp_clock_updates: 0,
            ptp_last_update_ms: 0,
            sntp_server_enabled: false,
            sntp_synced: false,
            sntp_stratum: 0,
            sntp_last_sync_ms: 0,
            sntp_offset_us: 0,
            sntp_rtt_us: 0,
            sntp_replies_sent: 0,
            sntp_server_ip: Ipv4Addr::UNSPECIFIED,
        }
    }

    /// Packs the boolean and transport state fields into the `"NLT1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.ptp_enabled {
            flags |= LAN_TIME_SYNC_FLAG_PTP_ENABLED;
        }
        if self.ptp_locked {
            flags |= LAN_TIME_SYNC_FLAG_PTP_LOCKED;
        }
        if self.ptp_has_sample {
            flags |= LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE;
        }
        if matches!(self.ptp_transport, PtpTransport::UdpIpv4) {
            flags |= LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP;
        }
        if self.sntp_server_enabled {
            flags |= LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED;
        }
        if self.sntp_synced {
            flags |= LAN_TIME_SYNC_FLAG_SNTP_SYNCED;
        }
        flags
    }

    /// Builds a deterministic clock-sync summary from live PTPv2 and SNTPv4 sources at `now_ms`.
    pub fn from_sources(
        ptp: Option<&PtpV2Client>,
        ptp_steps_removed: u16,
        sntp_server_stratum: Option<u8>,
        sntp_sample: Option<(&SntpClockSample, u32)>,
        sntp_replies_sent: u32,
        now_ms: u32,
    ) -> Self {
        let mut snap = Self::zero();
        snap.now_ms = now_ms;

        if let Some(client) = ptp {
            snap.ptp_enabled = true;
            snap.ptp_domain = client.domain_number();
            snap.ptp_transport = client.transport();
            snap.ptp_clock_updates = client.stats().clock_updates;
            if let Some(sample) = client.last_sample() {
                let locked = client.is_locked(now_ms);
                snap.ptp_locked = locked;
                snap.ptp_has_sample = true;
                snap.ptp_state = if locked {
                    PtpSyncState::Locked
                } else {
                    PtpSyncState::Holdover
                };
                snap.ptp_steps_removed = ptp_steps_removed;
                snap.ptp_gm_clock_id = sample.master_port.clock_id;
                snap.ptp_gm_port_number = sample.master_port.port_number;
                snap.ptp_offset_ns = sample.offset_ns;
                snap.ptp_mean_path_delay_ns = sample.mean_path_delay_ns;
                snap.ptp_smoothed_offset_ns = sample.smoothed_offset_ns;
                snap.ptp_last_update_ms = sample.updated_ms;
            } else {
                snap.ptp_locked = false;
                snap.ptp_has_sample = false;
                snap.ptp_state = PtpSyncState::Listening;
            }
        }

        snap.sntp_server_enabled = sntp_server_stratum.is_some();
        snap.sntp_replies_sent = sntp_replies_sent;
        if let Some((sample, sync_ms)) = sntp_sample {
            snap.sntp_synced = true;
            snap.sntp_stratum = sample.stratum;
            snap.sntp_last_sync_ms = sync_ms;
            snap.sntp_offset_us = sample.offset_us;
            snap.sntp_rtt_us = if sample.rtt_us > u32::MAX as u64 {
                u32::MAX
            } else {
                sample.rtt_us as u32
            };
            snap.sntp_server_ip = sample.server_ip;
        } else {
            snap.sntp_synced = false;
            snap.sntp_stratum = sntp_server_stratum.unwrap_or(0);
            snap.sntp_last_sync_ms = 0;
            snap.sntp_offset_us = 0;
            snap.sntp_rtt_us = 0;
            snap.sntp_server_ip = Ipv4Addr::UNSPECIFIED;
        }

        snap
    }
}

const fn validate_time_sync_summary(summary: &LanTimeSyncSummarySnapshot) -> Result<()> {
    if summary.sntp_stratum > SNTP_MAX_STRATUM {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.sntp_synced && summary.sntp_stratum == 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.ptp_enabled
        && (summary.ptp_locked
            || summary.ptp_has_sample
            || !matches!(summary.ptp_state, PtpSyncState::Disabled))
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.ptp_enabled && matches!(summary.ptp_state, PtpSyncState::Disabled) {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.ptp_locked
        && (!matches!(summary.ptp_state, PtpSyncState::Locked) || !summary.ptp_has_sample)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.ptp_locked && matches!(summary.ptp_state, PtpSyncState::Locked) {
        return Err(Status::INVALID_ARGUMENT);
    }
    if matches!(summary.ptp_state, PtpSyncState::Holdover) && !summary.ptp_has_sample {
        return Err(Status::INVALID_ARGUMENT);
    }
    if matches!(summary.ptp_state, PtpSyncState::Listening) && summary.ptp_has_sample {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes `summary` into a fixed 88-byte little-endian `"NLT1"` clock-sync summary payload with
/// a trailing Castagnoli CRC-32C checksum over `out[0..84]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_TIME_SYNC_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` contains incoherent PTPv2 or SNTP fields, or
/// `Ok(LAN_TIME_SYNC_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_time_sync_summary(
    summary: &LanTimeSyncSummarySnapshot,
    out: &mut [u8],
) -> Result<usize> {
    if out.len() < LAN_TIME_SYNC_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_time_sync_summary(summary)?;

    out[0..4].copy_from_slice(&LAN_TIME_SYNC_SUMMARY_MAGIC);
    out[4] = LAN_TIME_SYNC_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6] = summary.ptp_state.to_u8();
    out[7] = summary.ptp_domain;
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..14].copy_from_slice(&summary.ptp_steps_removed.to_le_bytes());
    out[14..16].copy_from_slice(&summary.ptp_gm_port_number.to_le_bytes());
    out[16..24].copy_from_slice(&summary.ptp_gm_clock_id);
    out[24..32].copy_from_slice(&summary.ptp_offset_ns.to_le_bytes());
    out[32..40].copy_from_slice(&summary.ptp_mean_path_delay_ns.to_le_bytes());
    out[40..48].copy_from_slice(&summary.ptp_smoothed_offset_ns.to_le_bytes());
    out[48..52].copy_from_slice(&summary.ptp_clock_updates.to_le_bytes());
    out[52..56].copy_from_slice(&summary.ptp_last_update_ms.to_le_bytes());
    out[56] = summary.sntp_stratum;
    out[57] = 0;
    out[58..60].copy_from_slice(&0u16.to_le_bytes());
    out[60..64].copy_from_slice(&summary.sntp_last_sync_ms.to_le_bytes());
    out[64..72].copy_from_slice(&summary.sntp_offset_us.to_le_bytes());
    out[72..76].copy_from_slice(&summary.sntp_rtt_us.to_le_bytes());
    out[76..80].copy_from_slice(&summary.sntp_replies_sent.to_le_bytes());
    out[80..84].copy_from_slice(&summary.sntp_server_ip.octets());

    let checksum = crc32c(&out[..84]);
    out[84..88].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_TIME_SYNC_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 88-byte `"NLT1"` clock-sync summary payload fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_TIME_SYNC_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, reserved flag bits, invalid or incoherent
/// PTPv2 state/flags, invalid SNTP stratum, non-zero reserved bytes `[57..60]`, or Castagnoli
/// CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_time_sync_summary(buf: &[u8]) -> Result<LanTimeSyncSummarySnapshot> {
    if buf.len() < LAN_TIME_SYNC_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_TIME_SYNC_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_TIME_SYNC_SUMMARY_MAGIC || buf[4] != LAN_TIME_SYNC_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_TIME_SYNC_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(ptp_state) = PtpSyncState::from_u8(buf[6]) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if buf[57] != 0 || buf[58] != 0 || buf[59] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[84], buf[85], buf[86], buf[87]]);
    if crc32c(&buf[..84]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let ptp_transport = if (flags & LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP) != 0 {
        PtpTransport::UdpIpv4
    } else {
        PtpTransport::Layer2
    };

    let summary = LanTimeSyncSummarySnapshot {
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        ptp_enabled: (flags & LAN_TIME_SYNC_FLAG_PTP_ENABLED) != 0,
        ptp_locked: (flags & LAN_TIME_SYNC_FLAG_PTP_LOCKED) != 0,
        ptp_has_sample: (flags & LAN_TIME_SYNC_FLAG_PTP_HAS_SAMPLE) != 0,
        ptp_transport,
        ptp_state,
        ptp_domain: buf[7],
        ptp_steps_removed: u16::from_le_bytes([buf[12], buf[13]]),
        ptp_gm_clock_id: [
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
        ],
        ptp_gm_port_number: u16::from_le_bytes([buf[14], buf[15]]),
        ptp_offset_ns: i64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]),
        ptp_mean_path_delay_ns: i64::from_le_bytes([
            buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38], buf[39],
        ]),
        ptp_smoothed_offset_ns: i64::from_le_bytes([
            buf[40], buf[41], buf[42], buf[43], buf[44], buf[45], buf[46], buf[47],
        ]),
        ptp_clock_updates: u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]),
        ptp_last_update_ms: u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]),
        sntp_server_enabled: (flags & LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED) != 0,
        sntp_synced: (flags & LAN_TIME_SYNC_FLAG_SNTP_SYNCED) != 0,
        sntp_stratum: buf[56],
        sntp_last_sync_ms: u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]),
        sntp_offset_us: i64::from_le_bytes([
            buf[64], buf[65], buf[66], buf[67], buf[68], buf[69], buf[70], buf[71],
        ]),
        sntp_rtt_us: u32::from_le_bytes([buf[72], buf[73], buf[74], buf[75]]),
        sntp_replies_sent: u32::from_le_bytes([buf[76], buf[77], buf[78], buf[79]]),
        sntp_server_ip: Ipv4Addr::new(buf[80], buf[81], buf[82], buf[83]),
    };

    validate_time_sync_summary(&summary)?;
    Ok(summary)
}

const fn fallback_time_sync_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanTimeSyncSummarySnapshot {
    let ptp_enabled = (health.active_subsystems & LAN_SUBSYSTEM_PTP) != 0;
    let ptp_has_sample = ptp_enabled && health.ptp_offset_ns.is_some();
    let ptp_locked = ptp_has_sample && health.ptp_locked;
    let ptp_state = if !ptp_enabled {
        PtpSyncState::Disabled
    } else if !ptp_has_sample {
        PtpSyncState::Listening
    } else if ptp_locked {
        PtpSyncState::Locked
    } else {
        PtpSyncState::Holdover
    };
    let (ptp_offset_ns, ptp_mean_path_delay_ns, ptp_smoothed_offset_ns, ptp_clock_updates) =
        if ptp_enabled {
            (
                match health.ptp_offset_ns {
                    Some(v) => v,
                    None => 0,
                },
                match health.ptp_mean_path_delay_ns {
                    Some(v) => v,
                    None => 0,
                },
                match health.ptp_smoothed_offset_ns {
                    Some(v) => v,
                    None => 0,
                },
                health.ptp_clock_updates,
            )
        } else {
            (0, 0, 0, 0)
        };
    LanTimeSyncSummarySnapshot {
        now_ms,
        ptp_enabled,
        ptp_locked,
        ptp_has_sample,
        ptp_transport: PtpTransport::Layer2,
        ptp_state,
        ptp_domain: 0,
        ptp_steps_removed: 0,
        ptp_gm_clock_id: [0u8; 8],
        ptp_gm_port_number: 0,
        ptp_offset_ns,
        ptp_mean_path_delay_ns,
        ptp_smoothed_offset_ns,
        ptp_clock_updates,
        ptp_last_update_ms: 0,
        sntp_server_enabled: (health.active_subsystems & LAN_SUBSYSTEM_SNTP) != 0,
        sntp_synced: false,
        sntp_stratum: 0,
        sntp_last_sync_ms: 0,
        sntp_offset_us: 0,
        sntp_rtt_us: 0,
        sntp_replies_sent: health.sntp_replies_sent,
        sntp_server_ip: Ipv4Addr::UNSPECIFIED,
    }
}

/// Copies up to `N` bytes of `src` into `dst` without splitting a UTF-8 code point, zero-padding
/// trailing bytes, and returns the byte length copied.
fn copy_utf8_prefix<const N: usize>(src: &str, dst: &mut [u8; N]) -> u8 {
    let bytes = src.as_bytes();
    let mut end = bytes.len().min(N);
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    dst[..end].copy_from_slice(&bytes[..end]);
    dst[end..].fill(0);
    end as u8
}

/// Point-in-time `Copy` summary of mDNS peer-cache state and the most recently heard active peer,
/// serialized into the fixed 128-byte `"NLM1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanMdnsSummarySnapshot {
    /// `true` when mDNS peer discovery is enabled on the sender.
    pub discovery_enabled: bool,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Count of active (non-expired) peers in the cache at [`Self::now_ms`].
    pub active_peers: u16,
    /// Count of active peers in the final 25% of their TTL refresh window.
    pub stale_peers: u16,
    /// Count of expired peers still occupying cache slots prior to pruning.
    pub expired_peers: u16,
    /// Fixed slot capacity of the sender's mDNS peer cache.
    pub capacity: u16,
    /// `true` when an active peer is populated in the `latest_*` fields.
    pub has_latest: bool,
    /// Valid UTF-8 prefix length in bytes of [`Self::service_type`] (`0..=32`).
    pub service_type_len: u8,
    /// Configured DNS-SD service type UTF-8 bytes, zero-padded to 32 bytes.
    pub service_type: [u8; LAN_MDNS_SUMMARY_SERVICE_MAX_LEN],
    /// Valid UTF-8 prefix length in bytes of [`Self::latest_hostname`] (`0..=48`).
    pub latest_hostname_len: u8,
    /// Hostname UTF-8 bytes of the most recently heard active peer, zero-padded to 48 bytes.
    pub latest_hostname: [u8; LAN_MDNS_SUMMARY_HOST_MAX_LEN],
    /// IPv4 address of the most recently heard active peer (`0.0.0.0` if none).
    pub latest_ipv4: Ipv4Addr,
    /// Service port of the most recently heard active peer (`0` if none).
    pub latest_port: u16,
    /// Advertised TTL in seconds of the most recently heard active peer (`0` if none).
    pub latest_ttl_secs: u32,
    /// Remaining TTL in whole seconds of the most recently heard active peer (`0` if none).
    pub latest_remaining_ttl_secs: u32,
    /// Monotonic millisecond timestamp when the most recently heard active peer was seen.
    pub latest_last_seen_ms: u32,
}

impl Default for LanMdnsSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanMdnsSummarySnapshot {
    /// Returns a zeroed mDNS peer-table summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            discovery_enabled: false,
            now_ms: 0,
            active_peers: 0,
            stale_peers: 0,
            expired_peers: 0,
            capacity: 0,
            has_latest: false,
            service_type_len: 0,
            service_type: [0u8; LAN_MDNS_SUMMARY_SERVICE_MAX_LEN],
            latest_hostname_len: 0,
            latest_hostname: [0u8; LAN_MDNS_SUMMARY_HOST_MAX_LEN],
            latest_ipv4: Ipv4Addr::UNSPECIFIED,
            latest_port: 0,
            latest_ttl_secs: 0,
            latest_remaining_ttl_secs: 0,
            latest_last_seen_ms: 0,
        }
    }

    /// Packs the boolean state fields into the `"NLM1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.discovery_enabled {
            flags |= LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED;
        }
        if self.has_latest {
            flags |= LAN_MDNS_SUMMARY_FLAG_HAS_LATEST;
        }
        flags
    }

    /// Returns the valid UTF-8 prefix of [`Self::service_type`], clamped to
    /// [`LAN_MDNS_SUMMARY_SERVICE_MAX_LEN`].
    pub fn service_type_str(&self) -> &str {
        let len = usize::from(self.service_type_len).min(LAN_MDNS_SUMMARY_SERVICE_MAX_LEN);
        core::str::from_utf8(&self.service_type[..len]).unwrap_or("")
    }

    /// Returns the valid UTF-8 prefix of [`Self::latest_hostname`], clamped to
    /// [`LAN_MDNS_SUMMARY_HOST_MAX_LEN`].
    pub fn latest_hostname_str(&self) -> &str {
        let len = usize::from(self.latest_hostname_len).min(LAN_MDNS_SUMMARY_HOST_MAX_LEN);
        core::str::from_utf8(&self.latest_hostname[..len]).unwrap_or("")
    }

    /// Captures a deterministic summary of `cache` at monotonic time `now_ms` without allocating.
    ///
    /// Copies UTF-8-boundary-safe prefixes of `cache.service_type()` (up to 32 bytes) and the
    /// latest active peer's hostname (up to 48 bytes).
    pub fn from_cache<const MAX_PEERS: usize>(
        cache: &MdnsPeerCache<'_, MAX_PEERS>,
        now_ms: u64,
    ) -> Self {
        let mut snap = Self::zero();
        snap.discovery_enabled = true;
        snap.now_ms = now_ms as u32;
        let (active, stale, expired) = cache.count_states(now_ms);
        snap.active_peers = u16::try_from(active).unwrap_or(u16::MAX);
        snap.stale_peers = u16::try_from(stale).unwrap_or(u16::MAX);
        snap.expired_peers = u16::try_from(expired).unwrap_or(u16::MAX);
        snap.capacity = u16::try_from(cache.capacity()).unwrap_or(u16::MAX);
        snap.service_type_len = copy_utf8_prefix(cache.service_type(), &mut snap.service_type);

        if let Some(peer) = cache.latest_active(now_ms) {
            snap.has_latest = true;
            snap.latest_hostname_len = copy_utf8_prefix(peer.hostname(), &mut snap.latest_hostname);
            snap.latest_ipv4 = peer.ipv4;
            snap.latest_port = peer.port;
            snap.latest_ttl_secs = peer.ttl_secs;
            snap.latest_remaining_ttl_secs = peer.remaining_ttl_secs(now_ms).min(peer.ttl_secs);
            snap.latest_last_seen_ms = peer.last_seen_ms as u32;
        }

        snap
    }
}

fn validate_mdns_summary(summary: &LanMdnsSummarySnapshot) -> Result<()> {
    let svc_len = usize::from(summary.service_type_len);
    let host_len = usize::from(summary.latest_hostname_len);
    if svc_len > LAN_MDNS_SUMMARY_SERVICE_MAX_LEN || host_len > LAN_MDNS_SUMMARY_HOST_MAX_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.stale_peers > summary.active_peers {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.has_latest {
        if !summary.discovery_enabled || summary.active_peers == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
    } else if summary.latest_hostname_len != 0
        || !summary.latest_ipv4.is_unspecified()
        || summary.latest_port != 0
        || summary.latest_ttl_secs != 0
        || summary.latest_remaining_ttl_secs != 0
        || summary.latest_last_seen_ms != 0
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.latest_remaining_ttl_secs > summary.latest_ttl_secs {
        return Err(Status::INVALID_ARGUMENT);
    }
    if core::str::from_utf8(&summary.service_type[..svc_len]).is_err() {
        return Err(Status::INVALID_ARGUMENT);
    }
    if core::str::from_utf8(&summary.latest_hostname[..host_len]).is_err() {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes `summary` into a fixed 128-byte little-endian `"NLM1"` mDNS peer-table summary payload
/// with a trailing Castagnoli CRC-32C checksum over `out[0..124]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_MDNS_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence or UTF-8 validation, or
/// `Ok(LAN_MDNS_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_mdns_summary(summary: &LanMdnsSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_MDNS_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_mdns_summary(summary)?;

    let svc_len = usize::from(summary.service_type_len);
    let host_len = usize::from(summary.latest_hostname_len);

    out[0..4].copy_from_slice(&LAN_MDNS_SUMMARY_MAGIC);
    out[4] = LAN_MDNS_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6] = summary.service_type_len;
    out[7] = summary.latest_hostname_len;
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..14].copy_from_slice(&summary.active_peers.to_le_bytes());
    out[14..16].copy_from_slice(&summary.stale_peers.to_le_bytes());
    out[16..18].copy_from_slice(&summary.expired_peers.to_le_bytes());
    out[18..20].copy_from_slice(&summary.capacity.to_le_bytes());
    out[20..24].copy_from_slice(&summary.latest_ipv4.octets());
    out[24..26].copy_from_slice(&summary.latest_port.to_le_bytes());
    out[26..28].copy_from_slice(&0u16.to_le_bytes());
    out[28..32].copy_from_slice(&summary.latest_ttl_secs.to_le_bytes());
    out[32..36].copy_from_slice(&summary.latest_remaining_ttl_secs.to_le_bytes());
    out[36..40].copy_from_slice(&summary.latest_last_seen_ms.to_le_bytes());
    out[40..40 + svc_len].copy_from_slice(&summary.service_type[..svc_len]);
    out[40 + svc_len..72].fill(0);
    out[72..72 + host_len].copy_from_slice(&summary.latest_hostname[..host_len]);
    out[72 + host_len..120].fill(0);
    out[120..124].fill(0);

    let checksum = crc32c(&out[..124]);
    out[124..128].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 128-byte `"NLM1"` mDNS peer-table summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_MDNS_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, out-of-range string
/// lengths, non-zero string padding or reserved bytes, invalid UTF-8, incoherent fields, or
/// Castagnoli CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_mdns_summary(buf: &[u8]) -> Result<LanMdnsSummarySnapshot> {
    if buf.len() < LAN_MDNS_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_MDNS_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_MDNS_SUMMARY_MAGIC || buf[4] != LAN_MDNS_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_MDNS_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let svc_len = usize::from(buf[6]);
    let host_len = usize::from(buf[7]);
    if svc_len > LAN_MDNS_SUMMARY_SERVICE_MAX_LEN || host_len > LAN_MDNS_SUMMARY_HOST_MAX_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }

    if buf[26] != 0
        || buf[27] != 0
        || buf[120] != 0
        || buf[121] != 0
        || buf[122] != 0
        || buf[123] != 0
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[40 + svc_len..72].iter().any(|&b| b != 0)
        || buf[72 + host_len..120].iter().any(|&b| b != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[124], buf[125], buf[126], buf[127]]);
    if crc32c(&buf[..124]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let mut service_type = [0u8; LAN_MDNS_SUMMARY_SERVICE_MAX_LEN];
    service_type[..svc_len].copy_from_slice(&buf[40..40 + svc_len]);
    let mut latest_hostname = [0u8; LAN_MDNS_SUMMARY_HOST_MAX_LEN];
    latest_hostname[..host_len].copy_from_slice(&buf[72..72 + host_len]);

    let summary = LanMdnsSummarySnapshot {
        discovery_enabled: (flags & LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED) != 0,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        active_peers: u16::from_le_bytes([buf[12], buf[13]]),
        stale_peers: u16::from_le_bytes([buf[14], buf[15]]),
        expired_peers: u16::from_le_bytes([buf[16], buf[17]]),
        capacity: u16::from_le_bytes([buf[18], buf[19]]),
        has_latest: (flags & LAN_MDNS_SUMMARY_FLAG_HAS_LATEST) != 0,
        service_type_len: buf[6],
        service_type,
        latest_hostname_len: buf[7],
        latest_hostname,
        latest_ipv4: Ipv4Addr::new(buf[20], buf[21], buf[22], buf[23]),
        latest_port: u16::from_le_bytes([buf[24], buf[25]]),
        latest_ttl_secs: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        latest_remaining_ttl_secs: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        latest_last_seen_ms: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
    };

    validate_mdns_summary(&summary)?;
    Ok(summary)
}

const fn fallback_mdns_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanMdnsSummarySnapshot {
    let discovery_enabled = (health.active_subsystems & LAN_SUBSYSTEM_MDNS) != 0;
    let mut snap = LanMdnsSummarySnapshot::zero();
    snap.discovery_enabled = discovery_enabled;
    snap.now_ms = now_ms;
    snap.active_peers = if discovery_enabled {
        health.mdns_peers
    } else {
        0
    };
    snap
}

/// Point-in-time `Copy` summary of ARP neighbor-cache state and the most recently observed active
/// neighbor, serialized into the fixed 48-byte `"NLA1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanArpSummarySnapshot {
    /// `true` when an [`ArpNeighborCache`] is enabled on the sender.
    pub cache_enabled: bool,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Count of active (non-expired) ARP neighbors at [`Self::now_ms`].
    pub active_neighbors: u16,
    /// Count of active ARP neighbors in the final 25% of their TTL window.
    pub stale_neighbors: u16,
    /// Count of expired ARP neighbors still occupying cache slots prior to pruning.
    pub expired_neighbors: u16,
    /// Fixed slot capacity of the sender's ARP neighbor cache.
    pub capacity: u16,
    /// `true` when an active ARP neighbor is populated in the `latest_*` fields.
    pub has_latest: bool,
    /// `true` when the latest active ARP neighbor was learned from a gratuitous ARP frame.
    pub latest_is_gratuitous: bool,
    /// IPv4 address of the most recently observed active ARP neighbor (`0.0.0.0` if none).
    pub latest_ipv4: Ipv4Addr,
    /// Ethernet MAC address of the most recently observed active ARP neighbor (`00:..:00` if none).
    pub latest_mac: MacAddr,
    /// Wrap-safe age in milliseconds since the latest active neighbor was last seen (`0` if none).
    pub latest_age_ms: u32,
    /// Remaining TTL in milliseconds of the latest active neighbor (`0` if none).
    pub latest_remaining_ttl_ms: u32,
    /// Configured default TTL in milliseconds of the sender's ARP neighbor cache.
    pub default_ttl_ms: u32,
}

impl Default for LanArpSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanArpSummarySnapshot {
    /// Returns a zeroed ARP neighbor-table summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            cache_enabled: false,
            now_ms: 0,
            active_neighbors: 0,
            stale_neighbors: 0,
            expired_neighbors: 0,
            capacity: 0,
            has_latest: false,
            latest_is_gratuitous: false,
            latest_ipv4: Ipv4Addr::UNSPECIFIED,
            latest_mac: MacAddr::ZERO,
            latest_age_ms: 0,
            latest_remaining_ttl_ms: 0,
            default_ttl_ms: 0,
        }
    }

    /// Packs the boolean state fields into the `"NLA1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.cache_enabled {
            flags |= LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED;
        }
        if self.has_latest {
            flags |= LAN_ARP_SUMMARY_FLAG_HAS_LATEST;
        }
        if self.latest_is_gratuitous {
            flags |= LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS;
        }
        flags
    }

    /// Captures a deterministic summary of `cache` at wrap-safe monotonic time `now_ms` without
    /// allocating.
    pub fn from_cache<const MAX_ENTRIES: usize>(
        cache: &ArpNeighborCache<MAX_ENTRIES>,
        now_ms: u32,
    ) -> Self {
        let mut snap = Self::zero();
        snap.cache_enabled = true;
        snap.now_ms = now_ms;
        let (active, stale, expired) = cache.count_states(now_ms);
        snap.active_neighbors = u16::try_from(active).unwrap_or(u16::MAX);
        snap.stale_neighbors = u16::try_from(stale).unwrap_or(u16::MAX);
        snap.expired_neighbors = u16::try_from(expired).unwrap_or(u16::MAX);
        snap.capacity = u16::try_from(cache.capacity()).unwrap_or(u16::MAX);
        snap.default_ttl_ms = cache.default_ttl_ms();

        if let Some(entry) = cache.latest_active(now_ms) {
            snap.has_latest = true;
            snap.latest_is_gratuitous = entry.is_gratuitous;
            snap.latest_ipv4 = entry.ip;
            snap.latest_mac = entry.mac;
            snap.latest_age_ms = entry.age_ms(now_ms);
            snap.latest_remaining_ttl_ms = entry.remaining_ttl_ms(now_ms);
        }

        snap
    }
}

const fn validate_arp_summary(summary: &LanArpSummarySnapshot) -> Result<()> {
    if summary.stale_neighbors > summary.active_neighbors {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.cache_enabled
        && (summary.has_latest
            || summary.latest_is_gratuitous
            || summary.active_neighbors != 0
            || summary.stale_neighbors != 0
            || summary.expired_neighbors != 0
            || summary.capacity != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.has_latest {
        if !summary.cache_enabled || summary.active_neighbors == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
    } else {
        let mac = summary.latest_mac.octets();
        let mac_is_zero =
            mac[0] == 0 && mac[1] == 0 && mac[2] == 0 && mac[3] == 0 && mac[4] == 0 && mac[5] == 0;
        if summary.latest_is_gratuitous
            || !summary.latest_ipv4.is_unspecified()
            || !mac_is_zero
            || summary.latest_age_ms != 0
            || summary.latest_remaining_ttl_ms != 0
        {
            return Err(Status::INVALID_ARGUMENT);
        }
    }
    Ok(())
}

/// Encodes `summary` into a fixed 48-byte little-endian `"NLA1"` ARP neighbor-table summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..44]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_ARP_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence validation, or
/// `Ok(LAN_ARP_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_arp_summary(summary: &LanArpSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_ARP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_arp_summary(summary)?;

    out[0..4].copy_from_slice(&LAN_ARP_SUMMARY_MAGIC);
    out[4] = LAN_ARP_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6..8].copy_from_slice(&0u16.to_le_bytes());
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..14].copy_from_slice(&summary.active_neighbors.to_le_bytes());
    out[14..16].copy_from_slice(&summary.stale_neighbors.to_le_bytes());
    out[16..18].copy_from_slice(&summary.expired_neighbors.to_le_bytes());
    out[18..20].copy_from_slice(&summary.capacity.to_le_bytes());
    out[20..24].copy_from_slice(&summary.latest_ipv4.octets());
    out[24..30].copy_from_slice(&summary.latest_mac.octets());
    out[30..32].copy_from_slice(&0u16.to_le_bytes());
    out[32..36].copy_from_slice(&summary.latest_age_ms.to_le_bytes());
    out[36..40].copy_from_slice(&summary.latest_remaining_ttl_ms.to_le_bytes());
    out[40..44].copy_from_slice(&summary.default_ttl_ms.to_le_bytes());

    let checksum = crc32c(&out[..44]);
    out[44..48].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_ARP_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 48-byte `"NLA1"` ARP neighbor-table summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_ARP_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, non-zero reserved bytes
/// (`[6..8]` or `[30..32]`), incoherent flags/counts/latest fields, or Castagnoli CRC-32C
/// mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_arp_summary(buf: &[u8]) -> Result<LanArpSummarySnapshot> {
    if buf.len() < LAN_ARP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_ARP_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_ARP_SUMMARY_MAGIC || buf[4] != LAN_ARP_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_ARP_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[6] != 0 || buf[7] != 0 || buf[30] != 0 || buf[31] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]]);
    if crc32c(&buf[..44]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let summary = LanArpSummarySnapshot {
        cache_enabled: (flags & LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED) != 0,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        active_neighbors: u16::from_le_bytes([buf[12], buf[13]]),
        stale_neighbors: u16::from_le_bytes([buf[14], buf[15]]),
        expired_neighbors: u16::from_le_bytes([buf[16], buf[17]]),
        capacity: u16::from_le_bytes([buf[18], buf[19]]),
        has_latest: (flags & LAN_ARP_SUMMARY_FLAG_HAS_LATEST) != 0,
        latest_is_gratuitous: (flags & LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS) != 0,
        latest_ipv4: Ipv4Addr::new(buf[20], buf[21], buf[22], buf[23]),
        latest_mac: MacAddr::new([buf[24], buf[25], buf[26], buf[27], buf[28], buf[29]]),
        latest_age_ms: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        latest_remaining_ttl_ms: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        default_ttl_ms: u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
    };

    validate_arp_summary(&summary)?;
    Ok(summary)
}

const fn fallback_arp_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanArpSummarySnapshot {
    let cache_enabled = (health.active_subsystems & LAN_SUBSYSTEM_ARP) != 0;
    let mut snap = LanArpSummarySnapshot::zero();
    snap.cache_enabled = cache_enabled;
    snap.now_ms = now_ms;
    snap.active_neighbors = if cache_enabled {
        health.arp_neighbors
    } else {
        0
    };
    snap
}

/// Point-in-time `Copy` summary of RFC 2236 IGMPv2 multicast group membership state and up to
/// [`LAN_IGMP_SUMMARY_MAX_GROUPS`] (`4`) joined multicast group addresses, serialized into the
/// fixed 64-byte `"NLI1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanIgmpSummarySnapshot {
    /// `true` when an [`IgmpV2Client`] is installed on the sender.
    pub client_enabled: bool,
    /// `true` when more joined groups exist than fit in the 4 inline group slots.
    pub truncated: bool,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Current number of actively joined multicast groups.
    pub active_groups: u16,
    /// Fixed slot capacity of the sender's [`IgmpV2Client`].
    pub capacity: u16,
    /// Current number of queued Leave Group frames waiting to be transmitted.
    pub pending_leaves: u16,
    /// Total IGMPv2 Membership Report frames transmitted.
    pub reports_sent: u32,
    /// Total IGMPv2 Leave Group frames transmitted.
    pub leaves_sent: u32,
    /// Total valid IGMPv2 General and Group-Specific Queries received.
    pub queries_received: u32,
    /// Total pending Membership Reports suppressed after hearing a peer report.
    pub reports_suppressed: u32,
    /// Total malformed IGMP-protocol frames rejected fail-closed.
    pub rejected_malformed: u32,
    /// Number of valid joined multicast group addresses populated in [`Self::groups`] (`0..=4`).
    pub listed_groups: u8,
    /// Up to 4 joined multicast group addresses in slot order; unused trailing slots are
    /// [`Ipv4Addr::UNSPECIFIED`].
    pub groups: [Ipv4Addr; LAN_IGMP_SUMMARY_MAX_GROUPS],
}

impl Default for LanIgmpSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanIgmpSummarySnapshot {
    /// Returns a zeroed IGMPv2 multicast group summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            client_enabled: false,
            truncated: false,
            now_ms: 0,
            active_groups: 0,
            capacity: 0,
            pending_leaves: 0,
            reports_sent: 0,
            leaves_sent: 0,
            queries_received: 0,
            reports_suppressed: 0,
            rejected_malformed: 0,
            listed_groups: 0,
            groups: [Ipv4Addr::UNSPECIFIED; LAN_IGMP_SUMMARY_MAX_GROUPS],
        }
    }

    /// Packs the boolean state fields into the `"NLI1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.client_enabled {
            flags |= LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED;
        }
        if self.truncated {
            flags |= LAN_IGMP_SUMMARY_FLAG_TRUNCATED;
        }
        flags
    }

    /// Returns the valid slice of inline joined multicast group addresses, clamped to
    /// [`LAN_IGMP_SUMMARY_MAX_GROUPS`].
    pub fn listed_group_slice(&self) -> &[Ipv4Addr] {
        let len = usize::from(self.listed_groups).min(LAN_IGMP_SUMMARY_MAX_GROUPS);
        &self.groups[..len]
    }

    /// Captures a deterministic summary of `client` at wrap-safe monotonic time `now_ms` without
    /// allocating.
    pub fn from_client<const MAX_GROUPS: usize>(
        client: &IgmpV2Client<MAX_GROUPS>,
        now_ms: u32,
    ) -> Self {
        let stats = client.stats();
        let active = client.group_count();
        let mut groups = [Ipv4Addr::UNSPECIFIED; LAN_IGMP_SUMMARY_MAX_GROUPS];
        let listed = client.snapshot_groups(&mut groups);
        let truncated = active > listed;

        Self {
            client_enabled: true,
            truncated,
            now_ms,
            active_groups: u16::try_from(active).unwrap_or(u16::MAX),
            capacity: u16::try_from(client.capacity()).unwrap_or(u16::MAX),
            pending_leaves: u16::try_from(client.pending_leave_count()).unwrap_or(u16::MAX),
            reports_sent: stats.reports_sent,
            leaves_sent: stats.leaves_sent,
            queries_received: stats.queries_received,
            reports_suppressed: stats.reports_suppressed,
            rejected_malformed: stats.rejected_malformed,
            listed_groups: listed as u8,
            groups,
        }
    }
}

const fn validate_igmp_summary(summary: &LanIgmpSummarySnapshot) -> Result<()> {
    let listed = summary.listed_groups as usize;
    if listed > LAN_IGMP_SUMMARY_MAX_GROUPS {
        return Err(Status::INVALID_ARGUMENT);
    }
    if (summary.listed_groups as u16) > summary.active_groups {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.client_enabled
        && (summary.truncated
            || summary.listed_groups != 0
            || summary.active_groups != 0
            || summary.capacity != 0
            || summary.pending_leaves != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.truncated
        && (!summary.client_enabled
            || summary.active_groups <= LAN_IGMP_SUMMARY_MAX_GROUPS as u16
            || summary.listed_groups != LAN_IGMP_SUMMARY_MAX_GROUPS as u8)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    let mut i = 0;
    while i < listed {
        if !is_joinable_multicast_group(summary.groups[i]) {
            return Err(Status::INVALID_ARGUMENT);
        }
        i += 1;
    }
    while i < LAN_IGMP_SUMMARY_MAX_GROUPS {
        if !summary.groups[i].is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        i += 1;
    }
    Ok(())
}

/// Encodes `summary` into a fixed 64-byte little-endian `"NLI1"` IGMPv2 multicast group summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_IGMP_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence or group-address validation, or
/// `Ok(LAN_IGMP_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_igmp_summary(summary: &LanIgmpSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_IGMP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_igmp_summary(summary)?;

    out[0..4].copy_from_slice(&LAN_IGMP_SUMMARY_MAGIC);
    out[4] = LAN_IGMP_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6] = summary.listed_groups;
    out[7] = 0;
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..14].copy_from_slice(&summary.active_groups.to_le_bytes());
    out[14..16].copy_from_slice(&summary.capacity.to_le_bytes());
    out[16..18].copy_from_slice(&summary.pending_leaves.to_le_bytes());
    out[18..20].copy_from_slice(&0u16.to_le_bytes());
    out[20..24].copy_from_slice(&summary.reports_sent.to_le_bytes());
    out[24..28].copy_from_slice(&summary.leaves_sent.to_le_bytes());
    out[28..32].copy_from_slice(&summary.queries_received.to_le_bytes());
    out[32..36].copy_from_slice(&summary.reports_suppressed.to_le_bytes());
    out[36..40].copy_from_slice(&summary.rejected_malformed.to_le_bytes());
    out[40..44].copy_from_slice(&summary.groups[0].octets());
    out[44..48].copy_from_slice(&summary.groups[1].octets());
    out[48..52].copy_from_slice(&summary.groups[2].octets());
    out[52..56].copy_from_slice(&summary.groups[3].octets());
    out[56..60].fill(0);

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLI1"` IGMPv2 multicast group summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_IGMP_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, non-zero reserved bytes
/// (`[7]`, `[18..20]`, `[56..60]`), invalid `listed_groups`, incoherent flags or counts,
/// non-joinable group addresses in active slots, non-zero addresses in unused slots, or Castagnoli
/// CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_igmp_summary(buf: &[u8]) -> Result<LanIgmpSummarySnapshot> {
    if buf.len() < LAN_IGMP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_IGMP_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_IGMP_SUMMARY_MAGIC || buf[4] != LAN_IGMP_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_IGMP_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let listed_groups = buf[6];
    if usize::from(listed_groups) > LAN_IGMP_SUMMARY_MAX_GROUPS {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[7] != 0
        || buf[18] != 0
        || buf[19] != 0
        || buf[56] != 0
        || buf[57] != 0
        || buf[58] != 0
        || buf[59] != 0
    {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);
    if crc32c(&buf[..60]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let groups = [
        Ipv4Addr::new(buf[40], buf[41], buf[42], buf[43]),
        Ipv4Addr::new(buf[44], buf[45], buf[46], buf[47]),
        Ipv4Addr::new(buf[48], buf[49], buf[50], buf[51]),
        Ipv4Addr::new(buf[52], buf[53], buf[54], buf[55]),
    ];

    let summary = LanIgmpSummarySnapshot {
        client_enabled: (flags & LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED) != 0,
        truncated: (flags & LAN_IGMP_SUMMARY_FLAG_TRUNCATED) != 0,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        active_groups: u16::from_le_bytes([buf[12], buf[13]]),
        capacity: u16::from_le_bytes([buf[14], buf[15]]),
        pending_leaves: u16::from_le_bytes([buf[16], buf[17]]),
        reports_sent: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        leaves_sent: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        queries_received: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        reports_suppressed: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        rejected_malformed: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        listed_groups,
        groups,
    };

    validate_igmp_summary(&summary)?;
    Ok(summary)
}

const fn fallback_igmp_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanIgmpSummarySnapshot {
    let client_enabled = (health.active_subsystems & LAN_SUBSYSTEM_IGMP) != 0;
    let mut snap = LanIgmpSummarySnapshot::zero();
    snap.client_enabled = client_enabled;
    snap.now_ms = now_ms;
    snap.active_groups = if client_enabled {
        health.igmp_groups
    } else {
        0
    };
    snap
}

/// Wire state code for the RFC 5227 IPv4 Address Conflict Detection monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AcdStateCode {
    /// No [`AcdMonitor`] is installed.
    #[default]
    Disabled = 0,
    /// Monitor is installed and idle.
    Idle = 1,
    /// Monitor is probing a candidate IPv4 address.
    Probing = 2,
    /// Monitor is announcing a claimed IPv4 address.
    Announcing = 3,
    /// Monitor is actively defending a claimed IPv4 address.
    Active = 4,
    /// Monitor retreated after an address conflict.
    Conflicted = 5,
}

impl AcdStateCode {
    /// Decodes a wire `u8` state byte into an [`AcdStateCode`].
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Disabled),
            1 => Some(Self::Idle),
            2 => Some(Self::Probing),
            3 => Some(Self::Announcing),
            4 => Some(Self::Active),
            5 => Some(Self::Conflicted),
            _ => None,
        }
    }

    /// Returns the wire `u8` encoding of this state.
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Converts an optional [`AcdState`] into its wire [`AcdStateCode`].
    pub const fn from_acd_state(state: Option<AcdState>) -> Self {
        match state {
            None => Self::Disabled,
            Some(AcdState::Idle) => Self::Idle,
            Some(AcdState::Probing { .. }) => Self::Probing,
            Some(AcdState::Announcing { .. }) => Self::Announcing,
            Some(AcdState::Active) => Self::Active,
            Some(AcdState::Conflicted { .. }) => Self::Conflicted,
        }
    }
}

/// Point-in-time `Copy` summary of Wake-on-LAN, RFC 5227 ACD, and fail-closed ACL state,
/// serialized into the fixed 64-byte `"NLW1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanSecuSummarySnapshot {
    /// `true` when a [`WolDetector`] is installed on the sender.
    pub wol_enabled: bool,
    /// `true` when an [`AcdMonitor`] is installed on the sender.
    pub acd_enabled: bool,
    /// `true` when a [`NetAclFilter`] is installed on the sender.
    pub acl_enabled: bool,
    /// Wire state code of the RFC 5227 ACD monitor.
    pub acd_state: AcdStateCode,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Total Wake-on-LAN magic packets accepted across Layer 2 and UDP.
    pub wol_wakes_matched: u32,
    /// Total Layer 2 EtherType `0x0842` Wake-on-LAN magic packets accepted.
    pub wol_l2_wakes_matched: u32,
    /// Total IPv4 UDP Wake-on-LAN magic packets accepted.
    pub wol_udp_wakes_matched: u32,
    /// Total Wake-on-LAN packets rejected due to a SecureOn password mismatch.
    pub wol_rejected_bad_password: u32,
    /// Total RFC 5227 address conflicts detected.
    pub acd_conflicts_detected: u32,
    /// Total RFC 5227 conflict defense announcements sent.
    pub acd_defenses_sent: u32,
    /// Total RFC 5227 conflict retreats recorded.
    pub acd_retreats: u32,
    /// Total frames evaluated by the fail-closed ACL filter.
    pub acl_inspected: u32,
    /// Total frames denied by IP, CIDR, ARP, or default ACL policy.
    pub acl_denied_ip: u32,
    /// Total frames denied by destination port ACL policy.
    pub acl_denied_port: u32,
    /// Total frames denied as malformed, fragmented, or unsupported by ACL policy.
    pub acl_denied_malformed: u32,
    /// Monitored non-zero candidate IPv4 address held by the ACD monitor, if any.
    pub acd_candidate_ip: Option<Ipv4Addr>,
}

impl Default for LanSecuSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanSecuSummarySnapshot {
    /// Returns a zeroed security summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            wol_enabled: false,
            acd_enabled: false,
            acl_enabled: false,
            acd_state: AcdStateCode::Disabled,
            now_ms: 0,
            wol_wakes_matched: 0,
            wol_l2_wakes_matched: 0,
            wol_udp_wakes_matched: 0,
            wol_rejected_bad_password: 0,
            acd_conflicts_detected: 0,
            acd_defenses_sent: 0,
            acd_retreats: 0,
            acl_inspected: 0,
            acl_denied_ip: 0,
            acl_denied_port: 0,
            acl_denied_malformed: 0,
            acd_candidate_ip: None,
        }
    }

    /// Packs the boolean state fields into the `"NLW1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.wol_enabled {
            flags |= LAN_SECU_SUMMARY_FLAG_WOL_ENABLED;
        }
        if self.acd_enabled {
            flags |= LAN_SECU_SUMMARY_FLAG_ACD_ENABLED;
        }
        if self.acl_enabled {
            flags |= LAN_SECU_SUMMARY_FLAG_ACL_ENABLED;
        }
        if self.acd_candidate_ip.is_some() {
            flags |= LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP;
        }
        flags
    }

    /// Returns `acl_denied_ip + acl_denied_port + acl_denied_malformed` using saturating
    /// arithmetic.
    pub const fn acl_total_denied(&self) -> u32 {
        self.acl_denied_ip
            .saturating_add(self.acl_denied_port)
            .saturating_add(self.acl_denied_malformed)
    }

    /// Captures a deterministic security summary from optional WoL, ACD, and ACL sources at
    /// `now_ms` without allocating.
    pub fn from_sources(
        wol: Option<&WolDetector>,
        acd: Option<&AcdMonitor>,
        acl: Option<&NetAclFilter>,
        now_ms: u32,
    ) -> Self {
        let mut snap = Self::zero();
        snap.now_ms = now_ms;

        if let Some(detector) = wol {
            let stats = detector.stats();
            snap.wol_enabled = true;
            snap.wol_wakes_matched = stats.wakes_matched;
            snap.wol_l2_wakes_matched = stats.l2_wakes_matched;
            snap.wol_udp_wakes_matched = stats.udp_wakes_matched;
            snap.wol_rejected_bad_password = stats.rejected_bad_password;
        }

        if let Some(monitor) = acd {
            let stats = monitor.stats();
            snap.acd_enabled = true;
            snap.acd_state = AcdStateCode::from_acd_state(Some(monitor.state()));
            snap.acd_conflicts_detected = stats.conflicts_detected;
            snap.acd_defenses_sent = stats.defenses_sent;
            snap.acd_retreats = stats.retreats;
            snap.acd_candidate_ip = match monitor.candidate_ip() {
                Some(ip) if !ip.is_unspecified() => Some(ip),
                _ => None,
            };
        }

        if let Some(filter) = acl {
            let stats = filter.stats();
            snap.acl_enabled = true;
            snap.acl_inspected = stats.inspected;
            snap.acl_denied_ip = stats.denied_ip;
            snap.acl_denied_port = stats.denied_port;
            snap.acl_denied_malformed = stats.denied_malformed;
        }

        snap
    }
}

const fn validate_secu_summary(summary: &LanSecuSummarySnapshot) -> Result<()> {
    if !summary.wol_enabled
        && (summary.wol_wakes_matched != 0
            || summary.wol_l2_wakes_matched != 0
            || summary.wol_udp_wakes_matched != 0
            || summary.wol_rejected_bad_password != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.acd_enabled {
        if !matches!(summary.acd_state, AcdStateCode::Disabled)
            || summary.acd_candidate_ip.is_some()
            || summary.acd_conflicts_detected != 0
            || summary.acd_defenses_sent != 0
            || summary.acd_retreats != 0
        {
            return Err(Status::INVALID_ARGUMENT);
        }
    } else if matches!(summary.acd_state, AcdStateCode::Disabled) {
        return Err(Status::INVALID_ARGUMENT);
    }
    if let Some(ip) = summary.acd_candidate_ip
        && ip.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.acl_enabled
        && (summary.acl_inspected != 0
            || summary.acl_denied_ip != 0
            || summary.acl_denied_port != 0
            || summary.acl_denied_malformed != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes `summary` into a fixed 64-byte little-endian `"NLW1"` WoL / ACD / ACL security summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_SECU_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence validation, or
/// `Ok(LAN_SECU_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_secu_summary(summary: &LanSecuSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_SECU_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_secu_summary(summary)?;

    let candidate_octets = match summary.acd_candidate_ip {
        Some(ip) => ip.octets(),
        None => [0u8; 4],
    };

    out[0..4].copy_from_slice(&LAN_SECU_SUMMARY_MAGIC);
    out[4] = LAN_SECU_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6] = summary.acd_state.to_u8();
    out[7] = 0;
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..16].copy_from_slice(&summary.wol_wakes_matched.to_le_bytes());
    out[16..20].copy_from_slice(&summary.wol_l2_wakes_matched.to_le_bytes());
    out[20..24].copy_from_slice(&summary.wol_udp_wakes_matched.to_le_bytes());
    out[24..28].copy_from_slice(&summary.wol_rejected_bad_password.to_le_bytes());
    out[28..32].copy_from_slice(&summary.acd_conflicts_detected.to_le_bytes());
    out[32..36].copy_from_slice(&summary.acd_defenses_sent.to_le_bytes());
    out[36..40].copy_from_slice(&summary.acd_retreats.to_le_bytes());
    out[40..44].copy_from_slice(&summary.acl_inspected.to_le_bytes());
    out[44..48].copy_from_slice(&summary.acl_denied_ip.to_le_bytes());
    out[48..52].copy_from_slice(&summary.acl_denied_port.to_le_bytes());
    out[52..56].copy_from_slice(&summary.acl_denied_malformed.to_le_bytes());
    out[56..60].copy_from_slice(&candidate_octets);

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_SECU_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLW1"` WoL / ACD / ACL security summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_SECU_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, invalid `acd_state`
/// (`> 5`), non-zero reserved byte `[7]`, incoherent flags/state/counters/candidate IP, or
/// Castagnoli CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_secu_summary(buf: &[u8]) -> Result<LanSecuSummarySnapshot> {
    if buf.len() < LAN_SECU_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_SECU_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_SECU_SUMMARY_MAGIC || buf[4] != LAN_SECU_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_SECU_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(acd_state) = AcdStateCode::from_u8(buf[6]) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if buf[7] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);
    if crc32c(&buf[..60]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let raw_candidate = Ipv4Addr::new(buf[56], buf[57], buf[58], buf[59]);
    let has_candidate = (flags & LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP) != 0;
    let acd_candidate_ip = if has_candidate {
        if raw_candidate.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Some(raw_candidate)
    } else {
        if !raw_candidate.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        None
    };

    let summary = LanSecuSummarySnapshot {
        wol_enabled: (flags & LAN_SECU_SUMMARY_FLAG_WOL_ENABLED) != 0,
        acd_enabled: (flags & LAN_SECU_SUMMARY_FLAG_ACD_ENABLED) != 0,
        acl_enabled: (flags & LAN_SECU_SUMMARY_FLAG_ACL_ENABLED) != 0,
        acd_state,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        wol_wakes_matched: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        wol_l2_wakes_matched: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
        wol_udp_wakes_matched: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        wol_rejected_bad_password: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        acd_conflicts_detected: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        acd_defenses_sent: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        acd_retreats: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        acl_inspected: u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
        acl_denied_ip: u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]]),
        acl_denied_port: u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]),
        acl_denied_malformed: u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]),
        acd_candidate_ip,
    };

    validate_secu_summary(&summary)?;
    Ok(summary)
}

const fn fallback_secu_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanSecuSummarySnapshot {
    let wol_enabled = (health.active_subsystems & LAN_SUBSYSTEM_WOL) != 0;
    let acd_enabled = (health.active_subsystems & LAN_SUBSYSTEM_ACD) != 0;
    let acl_enabled = (health.active_subsystems & LAN_SUBSYSTEM_ACL) != 0;
    let acd_state = if acd_enabled {
        match AcdStateCode::from_acd_state(health.acd_state) {
            AcdStateCode::Disabled => AcdStateCode::Idle,
            other => other,
        }
    } else {
        AcdStateCode::Disabled
    };

    let mut snap = LanSecuSummarySnapshot::zero();
    snap.wol_enabled = wol_enabled;
    snap.acd_enabled = acd_enabled;
    snap.acl_enabled = acl_enabled;
    snap.acd_state = acd_state;
    snap.now_ms = now_ms;
    snap.wol_wakes_matched = if wol_enabled {
        health.wol_wakes_matched
    } else {
        0
    };
    snap.acd_conflicts_detected = if acd_enabled { health.acd_conflicts } else { 0 };
    snap.acd_retreats = if acd_enabled { health.acd_retreats } else { 0 };
    snap.acl_denied_ip = if acl_enabled { health.acl_denied } else { 0 };
    snap
}

/// Point-in-time `Copy` summary of periodic UDP fleet-beacon TX and RX state, serialized into the
/// fixed 64-byte `"NLB1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanBeaconSummarySnapshot {
    /// `true` when a [`UdpBroadcastBeacon`] transmitter is installed on the sender.
    pub tx_enabled: bool,
    /// `true` when a [`UdpBroadcastBeaconRx`] receiver is installed on the sender.
    pub rx_enabled: bool,
    /// `true` when [`Self::rx_last_src_ip`] carries a valid non-zero peer IPv4 address.
    pub has_last_peer: bool,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Configured UDP destination port of the beacon transmitter (`0` when disabled).
    pub tx_dst_port: u16,
    /// Configured transmit interval in milliseconds of the beacon transmitter (`0` when disabled).
    pub tx_interval_ms: u32,
    /// Total beacon frames successfully emitted by the transmitter.
    pub tx_frames_sent: u32,
    /// Monotonic millisecond timestamp of the most recently emitted beacon frame.
    pub tx_last_sent_ms: u32,
    /// Saturating sum of `skipped_not_ready` and `buffer_too_small` transmit attempts.
    pub tx_skipped_or_small: u32,
    /// UDP payload length in bytes of the most recently emitted beacon frame.
    pub tx_last_payload_len: u16,
    /// Configured UDP destination port of the beacon receiver (`0` when disabled or wildcard).
    pub rx_dst_port: u16,
    /// Total beacon frames accepted by the beacon receiver.
    pub rx_frames_accepted: u32,
    /// Cumulative UDP payload bytes accepted by the beacon receiver.
    pub rx_bytes_received: u32,
    /// Total beacon frames rejected due to a magic prefix mismatch.
    pub rx_rejected_magic: u32,
    /// Total malformed, fragmented, or empty-payload frames rejected by the beacon receiver.
    pub rx_rejected_malformed: u32,
    /// Monotonic millisecond timestamp of the most recently accepted beacon frame.
    pub rx_last_rx_ms: u32,
    /// UDP payload length in bytes of the most recently accepted beacon frame.
    pub rx_last_payload_len: u16,
    /// Source IPv4 address of the most recently accepted beacon frame (`0.0.0.0` when none).
    pub rx_last_src_ip: Ipv4Addr,
}

impl Default for LanBeaconSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanBeaconSummarySnapshot {
    /// Returns a zeroed beacon summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            tx_enabled: false,
            rx_enabled: false,
            has_last_peer: false,
            now_ms: 0,
            tx_dst_port: 0,
            tx_interval_ms: 0,
            tx_frames_sent: 0,
            tx_last_sent_ms: 0,
            tx_skipped_or_small: 0,
            tx_last_payload_len: 0,
            rx_dst_port: 0,
            rx_frames_accepted: 0,
            rx_bytes_received: 0,
            rx_rejected_magic: 0,
            rx_rejected_malformed: 0,
            rx_last_rx_ms: 0,
            rx_last_payload_len: 0,
            rx_last_src_ip: Ipv4Addr::UNSPECIFIED,
        }
    }

    /// Packs the boolean state fields into the `"NLB1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.tx_enabled {
            flags |= LAN_BEACON_SUMMARY_FLAG_TX_ENABLED;
        }
        if self.rx_enabled {
            flags |= LAN_BEACON_SUMMARY_FLAG_RX_ENABLED;
        }
        if self.has_last_peer {
            flags |= LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER;
        }
        flags
    }

    /// Captures a deterministic beacon summary from optional TX and RX endpoints at `now_ms`
    /// without allocating.
    pub fn from_endpoints<const MAX_PAYLOAD: usize>(
        tx: Option<&UdpBroadcastBeacon<MAX_PAYLOAD>>,
        rx: Option<&UdpBroadcastBeaconRx>,
        now_ms: u32,
    ) -> Self {
        let mut snap = Self::zero();
        snap.now_ms = now_ms;

        if let Some(b) = tx {
            let s = b.stats();
            snap.tx_enabled = true;
            snap.tx_dst_port = b.dst_port();
            snap.tx_interval_ms = b.interval_ms();
            snap.tx_frames_sent = s.frames_sent;
            snap.tx_last_sent_ms = s.last_sent_ms;
            snap.tx_skipped_or_small = s.skipped_not_ready.saturating_add(s.buffer_too_small);
            snap.tx_last_payload_len = s.last_payload_len;
        }

        if let Some(r) = rx {
            let s = r.stats();
            let has_last_peer = s.frames_accepted > 0 && !s.last_src_ip.is_unspecified();
            snap.rx_enabled = true;
            snap.has_last_peer = has_last_peer;
            snap.rx_dst_port = r.dst_port();
            snap.rx_frames_accepted = s.frames_accepted;
            snap.rx_bytes_received = s.bytes_received;
            snap.rx_rejected_magic = s.rejected_magic;
            snap.rx_rejected_malformed = s.rejected_malformed;
            snap.rx_last_rx_ms = s.last_rx_ms;
            snap.rx_last_payload_len = s.last_payload_len;
            snap.rx_last_src_ip = if has_last_peer {
                s.last_src_ip
            } else {
                Ipv4Addr::UNSPECIFIED
            };
        }

        snap
    }
}

const fn validate_beacon_summary(summary: &LanBeaconSummarySnapshot) -> Result<()> {
    if !summary.tx_enabled
        && (summary.tx_dst_port != 0
            || summary.tx_interval_ms != 0
            || summary.tx_frames_sent != 0
            || summary.tx_last_sent_ms != 0
            || summary.tx_skipped_or_small != 0
            || summary.tx_last_payload_len != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.rx_enabled
        && (summary.has_last_peer
            || summary.rx_dst_port != 0
            || summary.rx_frames_accepted != 0
            || summary.rx_bytes_received != 0
            || summary.rx_rejected_magic != 0
            || summary.rx_rejected_malformed != 0
            || summary.rx_last_rx_ms != 0
            || summary.rx_last_payload_len != 0
            || !summary.rx_last_src_ip.is_unspecified())
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.has_last_peer {
        if !summary.rx_enabled
            || summary.rx_frames_accepted == 0
            || summary.rx_last_src_ip.is_unspecified()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
    } else if !summary.rx_last_src_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes `summary` into a fixed 64-byte little-endian `"NLB1"` fleet-beacon TX/RX summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_BEACON_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence validation, or
/// `Ok(LAN_BEACON_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_beacon_summary(
    summary: &LanBeaconSummarySnapshot,
    out: &mut [u8],
) -> Result<usize> {
    if out.len() < LAN_BEACON_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_beacon_summary(summary)?;

    out[0..4].copy_from_slice(&LAN_BEACON_SUMMARY_MAGIC);
    out[4] = LAN_BEACON_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6..8].copy_from_slice(&summary.tx_dst_port.to_le_bytes());
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..16].copy_from_slice(&summary.tx_interval_ms.to_le_bytes());
    out[16..20].copy_from_slice(&summary.tx_frames_sent.to_le_bytes());
    out[20..24].copy_from_slice(&summary.tx_last_sent_ms.to_le_bytes());
    out[24..28].copy_from_slice(&summary.tx_skipped_or_small.to_le_bytes());
    out[28..32].copy_from_slice(&summary.rx_frames_accepted.to_le_bytes());
    out[32..36].copy_from_slice(&summary.rx_rejected_magic.to_le_bytes());
    out[36..40].copy_from_slice(&summary.rx_rejected_malformed.to_le_bytes());
    out[40..44].copy_from_slice(&summary.rx_last_rx_ms.to_le_bytes());
    out[44..48].copy_from_slice(&summary.rx_last_src_ip.octets());
    out[48..50].copy_from_slice(&summary.rx_dst_port.to_le_bytes());
    out[50..52].copy_from_slice(&summary.tx_last_payload_len.to_le_bytes());
    out[52..54].copy_from_slice(&summary.rx_last_payload_len.to_le_bytes());
    out[54..56].copy_from_slice(&0u16.to_le_bytes());
    out[56..60].copy_from_slice(&summary.rx_bytes_received.to_le_bytes());

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_BEACON_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLB1"` fleet-beacon TX/RX summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_BEACON_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, non-zero reserved bytes
/// `[54..56]`, incoherent flags/fields, or Castagnoli CRC-32C mismatches with
/// `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_beacon_summary(buf: &[u8]) -> Result<LanBeaconSummarySnapshot> {
    if buf.len() < LAN_BEACON_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_BEACON_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_BEACON_SUMMARY_MAGIC || buf[4] != LAN_BEACON_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_BEACON_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[54] != 0 || buf[55] != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);
    if crc32c(&buf[..60]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let summary = LanBeaconSummarySnapshot {
        tx_enabled: (flags & LAN_BEACON_SUMMARY_FLAG_TX_ENABLED) != 0,
        rx_enabled: (flags & LAN_BEACON_SUMMARY_FLAG_RX_ENABLED) != 0,
        has_last_peer: (flags & LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER) != 0,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        tx_dst_port: u16::from_le_bytes([buf[6], buf[7]]),
        tx_interval_ms: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        tx_frames_sent: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
        tx_last_sent_ms: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        tx_skipped_or_small: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        tx_last_payload_len: u16::from_le_bytes([buf[50], buf[51]]),
        rx_dst_port: u16::from_le_bytes([buf[48], buf[49]]),
        rx_frames_accepted: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        rx_bytes_received: u32::from_le_bytes([buf[56], buf[57], buf[58], buf[59]]),
        rx_rejected_magic: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        rx_rejected_malformed: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        rx_last_rx_ms: u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
        rx_last_payload_len: u16::from_le_bytes([buf[52], buf[53]]),
        rx_last_src_ip: Ipv4Addr::new(buf[44], buf[45], buf[46], buf[47]),
    };

    validate_beacon_summary(&summary)?;
    Ok(summary)
}

const fn fallback_beacon_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanBeaconSummarySnapshot {
    let tx_enabled = (health.active_subsystems & LAN_SUBSYSTEM_BEACON_TX) != 0;
    let rx_enabled = (health.active_subsystems & LAN_SUBSYSTEM_BEACON_RX) != 0;
    let mut snap = LanBeaconSummarySnapshot::zero();
    snap.tx_enabled = tx_enabled;
    snap.rx_enabled = rx_enabled;
    snap.has_last_peer = false;
    snap.now_ms = now_ms;
    snap.tx_frames_sent = if tx_enabled {
        health.beacon_tx_frames
    } else {
        0
    };
    snap.rx_frames_accepted = if rx_enabled {
        health.beacon_rx_accepted
    } else {
        0
    };
    snap
}

/// Wire-encoded IPv4 address provisioning mode carried in `"NLD1"` DHCP summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum LanIpModeCode {
    /// Link carrier is down.
    #[default]
    LinkDown = 0,
    /// Static IPv4 address is configured.
    Static = 1,
    /// Link is up and discovering a DHCPv4 lease.
    DhcpDiscovering = 2,
    /// Active DHCPv4 lease is committed.
    DhcpBound = 3,
    /// Probing for an RFC 3927 link-local IPv4 address.
    LinkLocalProbing = 4,
    /// Active RFC 3927 link-local IPv4 address is claimed.
    LinkLocalActive = 5,
}

impl LanIpModeCode {
    /// Decodes a wire byte into [`LanIpModeCode`], returning `None` for unknown codes.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::LinkDown),
            1 => Some(Self::Static),
            2 => Some(Self::DhcpDiscovering),
            3 => Some(Self::DhcpBound),
            4 => Some(Self::LinkLocalProbing),
            5 => Some(Self::LinkLocalActive),
            _ => None,
        }
    }

    /// Encodes this mode into its canonical `"NLD1"` wire byte.
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Maps an [`AutoIpMode`] into its wire-encoded [`LanIpModeCode`].
    pub const fn from_auto_ip_mode(mode: AutoIpMode) -> Self {
        match mode {
            AutoIpMode::LinkDown => Self::LinkDown,
            AutoIpMode::DhcpDiscovering => Self::DhcpDiscovering,
            AutoIpMode::DhcpBound(_) => Self::DhcpBound,
            AutoIpMode::LinkLocalProbing => Self::LinkLocalProbing,
            AutoIpMode::LinkLocalActive(_) => Self::LinkLocalActive,
        }
    }
}

/// Wire-encoded RFC 2131 DHCPv4 client phase carried in `"NLD1"` DHCP summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum DhcpClientStateCode {
    /// Initial state before discovery starts.
    #[default]
    Init = 0,
    /// Waiting for a `DHCPOFFER`.
    Selecting = 1,
    /// Waiting for a `DHCPACK` after selecting an offer.
    Requesting = 2,
    /// Lease is committed and active before T1 renewal.
    Bound = 3,
    /// Lease is active past T1; sending renewal `DHCPREQUEST` frames.
    Renewing = 4,
    /// Lease is active past T2; broadcasting rebind `DHCPREQUEST` frames.
    Rebinding = 5,
    /// Discovery timed out or lease expired.
    ExpiredFallback = 6,
}

impl DhcpClientStateCode {
    /// Decodes a wire byte into [`DhcpClientStateCode`], returning `None` for unknown codes.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Init),
            1 => Some(Self::Selecting),
            2 => Some(Self::Requesting),
            3 => Some(Self::Bound),
            4 => Some(Self::Renewing),
            5 => Some(Self::Rebinding),
            6 => Some(Self::ExpiredFallback),
            _ => None,
        }
    }

    /// Encodes this state into its canonical `"NLD1"` wire byte.
    pub const fn to_u8(self) -> u8 {
        self as u8
    }

    /// Maps a [`Dhcpv4ClientState`] into its wire-encoded [`DhcpClientStateCode`].
    pub const fn from_client_state(state: Dhcpv4ClientState) -> Self {
        match state {
            Dhcpv4ClientState::Init => Self::Init,
            Dhcpv4ClientState::Selecting { .. } => Self::Selecting,
            Dhcpv4ClientState::Requesting { .. } => Self::Requesting,
            Dhcpv4ClientState::Bound(_) => Self::Bound,
            Dhcpv4ClientState::Renewing { .. } => Self::Renewing,
            Dhcpv4ClientState::Rebinding { .. } => Self::Rebinding,
            Dhcpv4ClientState::ExpiredFallback => Self::ExpiredFallback,
        }
    }
}

/// Point-in-time `Copy` summary of DHCPv4 client and Auto-IP addressing state, serialized into
/// the fixed 64-byte `"NLD1"` wire payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanDhcpSummarySnapshot {
    /// `true` when the link carrier is up.
    pub link_up: bool,
    /// Active IPv4 provisioning mode.
    pub ip_mode: LanIpModeCode,
    /// Current RFC 2131 DHCPv4 client state.
    pub dhcp_state: DhcpClientStateCode,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Active unicast IPv4 address when assigned.
    pub active_ip: Option<Ipv4Addr>,
    /// Active IPv4 subnet mask (`0.0.0.0` when no address is active).
    pub subnet_mask: Ipv4Addr,
    /// Optional active default gateway IPv4 address.
    pub gateway: Option<Ipv4Addr>,
    /// Optional active DNS resolver IPv4 address.
    pub dns: Option<Ipv4Addr>,
    /// Leasing DHCPv4 server IPv4 address (`0.0.0.0` when no lease is active).
    pub server_ip: Ipv4Addr,
    /// Committed DHCPv4 lease duration in seconds (`0` when no lease is active).
    pub lease_secs: u32,
    /// Whole seconds remaining on the active DHCPv4 lease (`0` when no lease is active).
    pub lease_remaining_secs: u32,
    /// Cumulative DHCPv4 leases committed from `DHCPACK` replies.
    pub leases_obtained: u32,
    /// Cumulative renewal `DHCPREQUEST` transmissions in `Renewing`.
    pub renew_attempts: u32,
    /// Cumulative rebind `DHCPREQUEST` transmissions in `Rebinding`.
    pub rebind_attempts: u32,
    /// Cumulative transitions into `ExpiredFallback`.
    pub fallback_count: u32,
}

impl Default for LanDhcpSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanDhcpSummarySnapshot {
    /// Returns a zeroed link-down DHCP summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            link_up: false,
            ip_mode: LanIpModeCode::LinkDown,
            dhcp_state: DhcpClientStateCode::Init,
            now_ms: 0,
            active_ip: None,
            subnet_mask: Ipv4Addr::UNSPECIFIED,
            gateway: None,
            dns: None,
            server_ip: Ipv4Addr::UNSPECIFIED,
            lease_secs: 0,
            lease_remaining_secs: 0,
            leases_obtained: 0,
            renew_attempts: 0,
            rebind_attempts: 0,
            fallback_count: 0,
        }
    }

    /// Packs the presence and link-state bits into the `"NLD1"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.link_up {
            flags |= LAN_DHCP_SUMMARY_FLAG_LINK_UP;
        }
        if self.active_ip.is_some() {
            flags |= LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP;
        }
        if self.gateway.is_some() {
            flags |= LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY;
        }
        if self.dns.is_some() {
            flags |= LAN_DHCP_SUMMARY_FLAG_HAS_DNS;
        }
        if self.lease_secs > 0 {
            flags |= LAN_DHCP_SUMMARY_FLAG_HAS_LEASE;
        }
        flags
    }

    /// Captures a deterministic DHCPv4 / Auto-IP summary from `auto_ip` at `now_ms` without
    /// allocating.
    pub fn from_auto_ip(auto_ip: &AutoIpManager<'_>, now_ms: u64) -> Self {
        let stats = auto_ip.dhcp_client().stats();
        let mode = auto_ip.mode();
        let (active_ip, subnet_mask, gateway, dns, server_ip, lease_secs, lease_remaining_secs) =
            match mode {
                AutoIpMode::DhcpBound(lease) => (
                    Some(lease.assigned_ip),
                    lease.subnet_mask,
                    lease.router.filter(|ip| !ip.is_unspecified()),
                    lease.dns.filter(|ip| !ip.is_unspecified()),
                    lease.server_ip,
                    lease.lease_secs,
                    lease.remaining_secs(now_ms),
                ),
                AutoIpMode::LinkLocalActive(ip) => (
                    Some(ip),
                    Ipv4Addr::new(255, 255, 0, 0),
                    None,
                    None,
                    Ipv4Addr::UNSPECIFIED,
                    0,
                    0,
                ),
                AutoIpMode::LinkDown
                | AutoIpMode::DhcpDiscovering
                | AutoIpMode::LinkLocalProbing => (
                    None,
                    Ipv4Addr::UNSPECIFIED,
                    None,
                    None,
                    Ipv4Addr::UNSPECIFIED,
                    0,
                    0,
                ),
            };

        Self {
            link_up: auto_ip.is_link_up(),
            ip_mode: LanIpModeCode::from_auto_ip_mode(mode),
            dhcp_state: DhcpClientStateCode::from_client_state(auto_ip.dhcp_client().state()),
            now_ms: now_ms as u32,
            active_ip,
            subnet_mask,
            gateway,
            dns,
            server_ip,
            lease_secs,
            lease_remaining_secs,
            leases_obtained: stats.leases_obtained,
            renew_attempts: stats.renew_attempts,
            rebind_attempts: stats.rebind_attempts,
            fallback_count: stats.fallback_count,
        }
    }
}

const fn validate_dhcp_summary(summary: &LanDhcpSummarySnapshot) -> Result<()> {
    if let Some(ip) = summary.active_ip
        && ip.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if let Some(gw) = summary.gateway
        && gw.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if let Some(dns) = summary.dns
        && dns.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.link_up
        && (!matches!(summary.ip_mode, LanIpModeCode::LinkDown)
            || summary.active_ip.is_some()
            || summary.lease_secs != 0
            || summary.lease_remaining_secs != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.active_ip.is_none()
        && (!summary.subnet_mask.is_unspecified()
            || summary.gateway.is_some()
            || summary.dns.is_some()
            || !summary.server_ip.is_unspecified()
            || summary.lease_secs != 0
            || summary.lease_remaining_secs != 0)
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.lease_secs == 0
        && (summary.lease_remaining_secs != 0 || !summary.server_ip.is_unspecified())
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.lease_remaining_secs > summary.lease_secs {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.lease_secs > 0
        && (!matches!(summary.ip_mode, LanIpModeCode::DhcpBound) || summary.active_ip.is_none())
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.subnet_mask.is_unspecified() {
        let raw = summary.subnet_mask.to_u32();
        let inv = !raw;
        if (inv & inv.wrapping_add(1)) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
    }
    Ok(())
}

/// Encodes `summary` into a fixed 64-byte little-endian `"NLD1"` DHCPv4 / Auto-IP lease summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_DHCP_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence validation, or
/// `Ok(LAN_DHCP_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_dhcp_summary(summary: &LanDhcpSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_DHCP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_dhcp_summary(summary)?;

    let active_ip = match summary.active_ip {
        Some(ip) => ip.octets(),
        None => [0u8; 4],
    };
    let gateway = match summary.gateway {
        Some(ip) => ip.octets(),
        None => [0u8; 4],
    };
    let dns = match summary.dns {
        Some(ip) => ip.octets(),
        None => [0u8; 4],
    };

    out[0..4].copy_from_slice(&LAN_DHCP_SUMMARY_MAGIC);
    out[4] = LAN_DHCP_SUMMARY_VERSION;
    out[5] = summary.flags();
    out[6] = summary.ip_mode.to_u8();
    out[7] = summary.dhcp_state.to_u8();
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..16].copy_from_slice(&active_ip);
    out[16..20].copy_from_slice(&summary.subnet_mask.octets());
    out[20..24].copy_from_slice(&gateway);
    out[24..28].copy_from_slice(&dns);
    out[28..32].copy_from_slice(&summary.server_ip.octets());
    out[32..36].copy_from_slice(&summary.lease_secs.to_le_bytes());
    out[36..40].copy_from_slice(&summary.lease_remaining_secs.to_le_bytes());
    out[40..44].copy_from_slice(&summary.leases_obtained.to_le_bytes());
    out[44..48].copy_from_slice(&summary.renew_attempts.to_le_bytes());
    out[48..52].copy_from_slice(&summary.rebind_attempts.to_le_bytes());
    out[52..56].copy_from_slice(&summary.fallback_count.to_le_bytes());
    out[56..60].copy_from_slice(&[0u8; 4]);

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLD1"` DHCPv4 / Auto-IP lease summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_DHCP_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, unknown flag bits, invalid `ip_mode` or
/// `dhcp_state`, non-zero reserved bytes `[56..60]`, incoherent flags/addresses/subnet mask/lease
/// fields, or Castagnoli CRC-32C mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_dhcp_summary(buf: &[u8]) -> Result<LanDhcpSummarySnapshot> {
    if buf.len() < LAN_DHCP_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_DHCP_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_DHCP_SUMMARY_MAGIC || buf[4] != LAN_DHCP_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let flags = buf[5];
    if (flags & !LAN_DHCP_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(ip_mode) = LanIpModeCode::from_u8(buf[6]) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(dhcp_state) = DhcpClientStateCode::from_u8(buf[7]) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    if buf[56..60] != [0u8; 4] {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);
    if crc32c(&buf[..60]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let raw_active_ip = Ipv4Addr::new(buf[12], buf[13], buf[14], buf[15]);
    let active_ip = if (flags & LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP) != 0 {
        if raw_active_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Some(raw_active_ip)
    } else {
        if !raw_active_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        None
    };

    let raw_gateway = Ipv4Addr::new(buf[20], buf[21], buf[22], buf[23]);
    let gateway = if (flags & LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY) != 0 {
        if raw_gateway.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Some(raw_gateway)
    } else {
        if !raw_gateway.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        None
    };

    let raw_dns = Ipv4Addr::new(buf[24], buf[25], buf[26], buf[27]);
    let dns = if (flags & LAN_DHCP_SUMMARY_FLAG_HAS_DNS) != 0 {
        if raw_dns.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Some(raw_dns)
    } else {
        if !raw_dns.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        None
    };

    let lease_secs = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    let has_lease = (flags & LAN_DHCP_SUMMARY_FLAG_HAS_LEASE) != 0;
    if has_lease != (lease_secs > 0) {
        return Err(Status::INVALID_ARGUMENT);
    }

    let summary = LanDhcpSummarySnapshot {
        link_up: (flags & LAN_DHCP_SUMMARY_FLAG_LINK_UP) != 0,
        ip_mode,
        dhcp_state,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        active_ip,
        subnet_mask: Ipv4Addr::new(buf[16], buf[17], buf[18], buf[19]),
        gateway,
        dns,
        server_ip: Ipv4Addr::new(buf[28], buf[29], buf[30], buf[31]),
        lease_secs,
        lease_remaining_secs: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        leases_obtained: u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]),
        renew_attempts: u32::from_le_bytes([buf[44], buf[45], buf[46], buf[47]]),
        rebind_attempts: u32::from_le_bytes([buf[48], buf[49], buf[50], buf[51]]),
        fallback_count: u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]),
    };

    validate_dhcp_summary(&summary)?;
    Ok(summary)
}

const fn fallback_dhcp_from_health(
    health: &LanHealthSnapshot,
    now_ms: u32,
) -> LanDhcpSummarySnapshot {
    let mut snap = LanDhcpSummarySnapshot::zero();
    snap.now_ms = now_ms;
    if !health.link_up {
        return snap;
    }
    snap.link_up = true;
    snap.ip_mode = LanIpModeCode::from_auto_ip_mode(health.auto_ip_mode);
    snap.dhcp_state = match health.auto_ip_mode {
        AutoIpMode::LinkDown => DhcpClientStateCode::Init,
        AutoIpMode::DhcpDiscovering => DhcpClientStateCode::Selecting,
        AutoIpMode::DhcpBound(_) => DhcpClientStateCode::Bound,
        AutoIpMode::LinkLocalProbing | AutoIpMode::LinkLocalActive(_) => {
            DhcpClientStateCode::ExpiredFallback
        }
    };
    let active_ip = match health.active_ip {
        Some(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    };
    snap.active_ip = active_ip;
    snap.subnet_mask = if active_ip.is_some() {
        if matches!(snap.ip_mode, LanIpModeCode::LinkLocalActive) {
            Ipv4Addr::new(255, 255, 0, 0)
        } else {
            Ipv4Addr::new(255, 255, 255, 0)
        }
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    snap
}

/// Divides `n` by non-zero `d` using only 32-bit division and constant shifts so 32-bit targets
/// emit no 64-bit division helpers (`__udivdi3` / `__umoddi3`).
#[inline(always)]
pub(crate) const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let hi = (n >> 32) as u32;
    let lo = n as u32;

    let w3 = hi >> 16;
    let w2 = hi & 0xFFFF;
    let w1 = lo >> 16;
    let w0 = lo & 0xFFFF;

    let q3 = w3 / d32;
    let r3 = w3 % d32;

    let n2 = (r3 << 16) | w2;
    let q2 = n2 / d32;
    let r2 = n2 % d32;

    let n1 = (r2 << 16) | w1;
    let q1 = n1 / d32;
    let r1 = n1 % d32;

    let n0 = (r1 << 16) | w0;
    let q0 = n0 / d32;

    let q_hi = (q3 << 16) | q2;
    let q_lo = (q1 << 16) | q0;
    ((q_hi as u64) << 32) | (q_lo as u64)
}

/// Converts milliseconds to saturating whole seconds (`u32`) without 64-bit division.
#[inline(always)]
pub(crate) const fn ms_to_secs_u32(ms: u64) -> u32 {
    let secs = div_u64_by_u16(ms, 1_000);
    if secs > u32::MAX as u64 {
        u32::MAX
    } else {
        secs as u32
    }
}

/// Point-in-time `Copy` unified node health summary aggregating verdict, IPv4 mode, per-subsystem
/// health bitmask, peer/neighbor gauges, and error counters into the fixed 64-byte `"NLSU"` wire
/// payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanFullSummarySnapshot {
    /// Overall operational health verdict.
    pub verdict: LanHealthVerdict,
    /// Active IPv4 provisioning mode.
    pub ip_mode: LanIpModeCode,
    /// `true` when the link carrier is up.
    pub link_up: bool,
    /// `true` when graceful stack shutdown is in progress.
    pub shutting_down: bool,
    /// `true` when the PTPv2 slave clock is locked.
    pub ptp_locked: bool,
    /// `true` when RFC 5227 ACD is currently in conflict retreat.
    pub acd_conflicted: bool,
    /// Sender-side monotonic timestamp in milliseconds when this summary was captured.
    pub now_ms: u32,
    /// Active unicast IPv4 address when assigned.
    pub active_ip: Option<Ipv4Addr>,
    /// Bitmask of healthy subsystems (`LAN_FULL_HEALTH_*`, bits `0..=10`).
    pub subsystem_health_mask: u32,
    /// Bitmask of installed subsystems (`LAN_SUBSYSTEM_*` zero-extended to `u32`).
    pub active_subsystems: u32,
    /// Accumulated link uptime in whole seconds.
    pub uptime_secs: u32,
    /// Total UDP diagnostic replies emitted by [`UdpDiagResponder`].
    pub total_diag_replies_sent: u32,
    /// Cumulative receive error and drop count across active subsystems.
    pub rx_error_or_drop_count: u32,
    /// Cumulative transmit drop and error count across active subsystems.
    pub tx_drop_or_error_count: u32,
    /// Number of active ARP neighbors at [`Self::now_ms`].
    pub arp_neighbors: u16,
    /// Number of active discovered mDNS peers at [`Self::now_ms`].
    pub mdns_peers: u16,
    /// Number of active tracked fleet health peers at [`Self::now_ms`].
    pub health_peers_active: u16,
    /// Number of joined IGMPv2 multicast groups.
    pub igmp_groups: u16,
    /// Number of active LLDP neighbors at [`Self::now_ms`].
    pub lldp_neighbors: u16,
    /// Cumulative link carrier transitions (`up + down`, clamped to `u16::MAX`).
    pub link_flaps: u16,
    /// Total frames denied by the installed ACL filter.
    pub acl_denied: u32,
    /// Total malformed frames recorded across active subsystems.
    pub malformed_frames: u32,
}

impl Default for LanFullSummarySnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

impl LanFullSummarySnapshot {
    /// Returns a zeroed faulted, link-down summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            verdict: LanHealthVerdict::Faulted,
            ip_mode: LanIpModeCode::LinkDown,
            link_up: false,
            shutting_down: false,
            ptp_locked: false,
            acd_conflicted: false,
            now_ms: 0,
            active_ip: None,
            subsystem_health_mask: 0,
            active_subsystems: 0,
            uptime_secs: 0,
            total_diag_replies_sent: 0,
            rx_error_or_drop_count: 0,
            tx_drop_or_error_count: 0,
            arp_neighbors: 0,
            mdns_peers: 0,
            health_peers_active: 0,
            igmp_groups: 0,
            lldp_neighbors: 0,
            link_flaps: 0,
            acl_denied: 0,
            malformed_frames: 0,
        }
    }

    /// Packs the boolean state and IP presence bits into the `"NLSU"` wire flag byte.
    pub const fn flags(&self) -> u8 {
        let mut flags = 0u8;
        if self.link_up {
            flags |= LAN_FULL_SUMMARY_FLAG_LINK_UP;
        }
        if self.shutting_down {
            flags |= LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN;
        }
        if self.active_ip.is_some() {
            flags |= LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP;
        }
        if self.ptp_locked {
            flags |= LAN_FULL_SUMMARY_FLAG_PTP_LOCKED;
        }
        if self.acd_conflicted {
            flags |= LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED;
        }
        flags
    }

    /// Derives a coherent unified summary from a [`LanHealthSnapshot`] without allocating.
    pub const fn from_health(
        health: &LanHealthSnapshot,
        now_ms: u32,
        uptime_secs: u32,
        total_diag_replies_sent: u32,
    ) -> Self {
        let acd_conflicted = matches!(health.acd_state, Some(AcdState::Conflicted { .. }));
        let active_ip = if health.link_up {
            match health.active_ip {
                Some(ip) if !ip.is_unspecified() => Some(ip),
                _ => None,
            }
        } else {
            None
        };
        let ip_mode = if health.link_up {
            LanIpModeCode::from_auto_ip_mode(health.auto_ip_mode)
        } else {
            LanIpModeCode::LinkDown
        };

        let subs = health.active_subsystems;
        let mut mask = 0u32;
        if health.link_up {
            mask |= LAN_FULL_HEALTH_LINK;
        }
        if active_ip.is_some() {
            mask |= LAN_FULL_HEALTH_DHCP;
        }
        if health.link_up && (subs & LAN_SUBSYSTEM_ARP) != 0 {
            mask |= LAN_FULL_HEALTH_ARP;
        }
        if (subs & LAN_SUBSYSTEM_HEALTH_PEERS) != 0 {
            mask |= LAN_FULL_HEALTH_PEERS;
        }
        if health.ptp_locked || (subs & LAN_SUBSYSTEM_SNTP) != 0 {
            mask |= LAN_FULL_HEALTH_TIME;
        }
        if health.link_up && !health.shutting_down && (subs & LAN_SUBSYSTEM_MDNS) != 0 {
            mask |= LAN_FULL_HEALTH_MDNS;
        }
        if (subs & LAN_SUBSYSTEM_IGMP) != 0 {
            mask |= LAN_FULL_HEALTH_IGMP;
        }
        if ((subs & (LAN_SUBSYSTEM_WOL | LAN_SUBSYSTEM_ACD | LAN_SUBSYSTEM_ACL)) != 0)
            && !acd_conflicted
        {
            mask |= LAN_FULL_HEALTH_SECURITY;
        }
        if (subs & (LAN_SUBSYSTEM_BEACON_TX | LAN_SUBSYSTEM_BEACON_RX)) != 0 {
            mask |= LAN_FULL_HEALTH_BEACON;
        }
        if (subs & (LAN_SUBSYSTEM_LLDP_TX | LAN_SUBSYSTEM_LLDP_RX)) != 0 {
            mask |= LAN_FULL_HEALTH_LLDP;
        }
        if (subs & LAN_SUBSYSTEM_UDP_DIAG) != 0 {
            mask |= LAN_FULL_HEALTH_UDP_DIAG;
        }

        Self {
            verdict: health.verdict,
            ip_mode,
            link_up: health.link_up,
            shutting_down: health.shutting_down,
            ptp_locked: health.ptp_locked,
            acd_conflicted,
            now_ms,
            active_ip,
            subsystem_health_mask: mask,
            active_subsystems: subs as u32,
            uptime_secs,
            total_diag_replies_sent,
            rx_error_or_drop_count: health.acl_denied.saturating_add(health.malformed_frames),
            tx_drop_or_error_count: health.acd_retreats,
            arp_neighbors: health.arp_neighbors,
            mdns_peers: health.mdns_peers,
            health_peers_active: 0,
            igmp_groups: health.igmp_groups,
            lldp_neighbors: health.lldp_neighbors,
            link_flaps: 0,
            acl_denied: health.acl_denied,
            malformed_frames: health.malformed_frames,
        }
    }
}

const fn validate_full_summary(summary: &LanFullSummarySnapshot) -> Result<()> {
    if (summary.subsystem_health_mask & !LAN_FULL_HEALTH_VALID_MASK) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if let Some(ip) = summary.active_ip
        && ip.is_unspecified()
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    let link_bit_set = (summary.subsystem_health_mask & LAN_FULL_HEALTH_LINK) != 0;
    if link_bit_set != summary.link_up {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !summary.link_up
        && (!matches!(summary.ip_mode, LanIpModeCode::LinkDown) || summary.active_ip.is_some())
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    if summary.acd_conflicted && (summary.subsystem_health_mask & LAN_FULL_HEALTH_SECURITY) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(())
}

/// Encodes `summary` into a fixed 64-byte little-endian `"NLSU"` unified node health summary
/// payload with a trailing Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_FULL_SUMMARY_WIRE_LEN`,
/// `Err(Status::INVALID_ARGUMENT)` when `summary` fails coherence validation, or
/// `Ok(LAN_FULL_SUMMARY_WIRE_LEN)` on success.
pub fn encode_lan_full_summary(summary: &LanFullSummarySnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_FULL_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    validate_full_summary(summary)?;

    let active_ip = match summary.active_ip {
        Some(ip) => ip.octets(),
        None => [0u8; 4],
    };
    let verdict_byte = match summary.verdict {
        LanHealthVerdict::Ready => 0u8,
        LanHealthVerdict::Degraded => 1u8,
        LanHealthVerdict::Faulted => 2u8,
    };

    out[0..4].copy_from_slice(&LAN_FULL_SUMMARY_MAGIC);
    out[4] = LAN_FULL_SUMMARY_VERSION;
    out[5] = verdict_byte;
    out[6] = summary.ip_mode.to_u8();
    out[7] = summary.flags();
    out[8..12].copy_from_slice(&summary.now_ms.to_le_bytes());
    out[12..16].copy_from_slice(&active_ip);
    out[16..20].copy_from_slice(&summary.subsystem_health_mask.to_le_bytes());
    out[20..24].copy_from_slice(&summary.active_subsystems.to_le_bytes());
    out[24..28].copy_from_slice(&summary.uptime_secs.to_le_bytes());
    out[28..32].copy_from_slice(&summary.total_diag_replies_sent.to_le_bytes());
    out[32..36].copy_from_slice(&summary.rx_error_or_drop_count.to_le_bytes());
    out[36..40].copy_from_slice(&summary.tx_drop_or_error_count.to_le_bytes());
    out[40..42].copy_from_slice(&summary.arp_neighbors.to_le_bytes());
    out[42..44].copy_from_slice(&summary.mdns_peers.to_le_bytes());
    out[44..46].copy_from_slice(&summary.health_peers_active.to_le_bytes());
    out[46..48].copy_from_slice(&summary.igmp_groups.to_le_bytes());
    out[48..50].copy_from_slice(&summary.lldp_neighbors.to_le_bytes());
    out[50..52].copy_from_slice(&summary.link_flaps.to_le_bytes());
    out[52..56].copy_from_slice(&summary.acl_denied.to_le_bytes());
    out[56..60].copy_from_slice(&summary.malformed_frames.to_le_bytes());

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_FULL_SUMMARY_WIRE_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLSU"` unified node health summary payload
/// fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `buf.len() < LAN_FULL_SUMMARY_WIRE_LEN`.
/// Rejects trailing bytes, unknown magic or version, invalid `verdict` or `ip_mode`, unknown flag
/// or subsystem health bits, incoherent state/address/mask fields, or Castagnoli CRC-32C
/// mismatches with `Err(Status::INVALID_ARGUMENT)`.
pub fn decode_lan_full_summary(buf: &[u8]) -> Result<LanFullSummarySnapshot> {
    if buf.len() < LAN_FULL_SUMMARY_WIRE_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if buf.len() != LAN_FULL_SUMMARY_WIRE_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if buf[0..4] != LAN_FULL_SUMMARY_MAGIC || buf[4] != LAN_FULL_SUMMARY_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let verdict = match buf[5] {
        0 => LanHealthVerdict::Ready,
        1 => LanHealthVerdict::Degraded,
        2 => LanHealthVerdict::Faulted,
        _ => return Err(Status::INVALID_ARGUMENT),
    };
    let Some(ip_mode) = LanIpModeCode::from_u8(buf[6]) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let flags = buf[7];
    if (flags & !LAN_FULL_SUMMARY_VALID_FLAGS) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let expected_crc = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]);
    if crc32c(&buf[..60]) != expected_crc {
        return Err(Status::INVALID_ARGUMENT);
    }

    let raw_active_ip = Ipv4Addr::new(buf[12], buf[13], buf[14], buf[15]);
    let active_ip = if (flags & LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP) != 0 {
        if raw_active_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Some(raw_active_ip)
    } else {
        if !raw_active_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        None
    };

    let summary = LanFullSummarySnapshot {
        verdict,
        ip_mode,
        link_up: (flags & LAN_FULL_SUMMARY_FLAG_LINK_UP) != 0,
        shutting_down: (flags & LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN) != 0,
        ptp_locked: (flags & LAN_FULL_SUMMARY_FLAG_PTP_LOCKED) != 0,
        acd_conflicted: (flags & LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED) != 0,
        now_ms: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
        active_ip,
        subsystem_health_mask: u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
        active_subsystems: u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]),
        uptime_secs: u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]),
        total_diag_replies_sent: u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]),
        rx_error_or_drop_count: u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]),
        tx_drop_or_error_count: u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]),
        arp_neighbors: u16::from_le_bytes([buf[40], buf[41]]),
        mdns_peers: u16::from_le_bytes([buf[42], buf[43]]),
        health_peers_active: u16::from_le_bytes([buf[44], buf[45]]),
        igmp_groups: u16::from_le_bytes([buf[46], buf[47]]),
        lldp_neighbors: u16::from_le_bytes([buf[48], buf[49]]),
        link_flaps: u16::from_le_bytes([buf[50], buf[51]]),
        acl_denied: u32::from_le_bytes([buf[52], buf[53], buf[54], buf[55]]),
        malformed_frames: u32::from_le_bytes([buf[56], buf[57], buf[58], buf[59]]),
    };

    validate_full_summary(&summary)?;
    Ok(summary)
}

/// Borrowed diagnostic context passed to
/// [`UdpDiagResponder::handle_ethernet_frame_with_diag_context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpDiagContext<'a> {
    /// Required node health snapshot used for `"HLTH"` replies and `"STAT"`/`"TIME"`/`"MDNS"`/
    /// `"ARPS"`/`"IGMP"`/`"SECU"`/`"BEAC"`/`"DHCP"`/`"SUMM"` fallbacks.
    pub health: &'a LanHealthSnapshot,
    /// Optional fleet peer summary used for `"PEER"` replies.
    pub fleet: Option<&'a LanHealthFleetSummary>,
    /// Optional live stack counter snapshot used for `"STAT"` replies.
    pub counters: Option<&'a LanStackCountersSnapshot>,
    /// Optional LLDP neighbor-table summary used for `"LLDP"` replies.
    pub lldp: Option<&'a LanLldpSummarySnapshot>,
    /// Optional PTPv2/SNTP clock-sync summary used for `"TIME"` replies.
    pub time_sync: Option<&'a LanTimeSyncSummarySnapshot>,
    /// Optional mDNS peer-table summary used for `"MDNS"` replies.
    pub mdns: Option<&'a LanMdnsSummarySnapshot>,
    /// Optional ARP neighbor-table summary used for `"ARPS"` replies.
    pub arp: Option<&'a LanArpSummarySnapshot>,
    /// Optional IGMPv2 multicast group summary used for `"IGMP"` replies.
    pub igmp: Option<&'a LanIgmpSummarySnapshot>,
    /// Optional WoL / ACD / ACL security summary used for `"SECU"` replies.
    pub secu: Option<&'a LanSecuSummarySnapshot>,
    /// Optional fleet-beacon TX/RX summary used for `"BEAC"` replies.
    pub beacon: Option<&'a LanBeaconSummarySnapshot>,
    /// Optional DHCPv4 / Auto-IP lease summary used for `"DHCP"` replies.
    pub dhcp: Option<&'a LanDhcpSummarySnapshot>,
    /// Optional unified node health summary used for `"SUMM"` replies.
    pub full_summary: Option<&'a LanFullSummarySnapshot>,
}

impl<'a> UdpDiagContext<'a> {
    /// Creates a diagnostic context carrying `health` with all optional summaries unset.
    pub const fn new(health: &'a LanHealthSnapshot) -> Self {
        Self {
            health,
            fleet: None,
            counters: None,
            lldp: None,
            time_sync: None,
            mdns: None,
            arp: None,
            igmp: None,
            secu: None,
            beacon: None,
            dhcp: None,
            full_summary: None,
        }
    }

    /// Attaches a fleet peer summary for `"PEER"` replies.
    pub const fn with_fleet(mut self, fleet: &'a LanHealthFleetSummary) -> Self {
        self.fleet = Some(fleet);
        self
    }

    /// Attaches a live stack counter snapshot for `"STAT"` replies.
    pub const fn with_counters(mut self, counters: &'a LanStackCountersSnapshot) -> Self {
        self.counters = Some(counters);
        self
    }

    /// Attaches an LLDP neighbor-table summary for `"LLDP"` replies.
    pub const fn with_lldp(mut self, lldp: &'a LanLldpSummarySnapshot) -> Self {
        self.lldp = Some(lldp);
        self
    }

    /// Attaches a PTPv2/SNTP clock-sync summary for `"TIME"` replies.
    pub const fn with_time_sync(mut self, time_sync: &'a LanTimeSyncSummarySnapshot) -> Self {
        self.time_sync = Some(time_sync);
        self
    }

    /// Attaches an mDNS peer-table summary for `"MDNS"` replies.
    pub const fn with_mdns(mut self, mdns: &'a LanMdnsSummarySnapshot) -> Self {
        self.mdns = Some(mdns);
        self
    }

    /// Attaches an ARP neighbor-table summary for `"ARPS"` replies.
    pub const fn with_arp(mut self, arp: &'a LanArpSummarySnapshot) -> Self {
        self.arp = Some(arp);
        self
    }

    /// Attaches an IGMPv2 multicast group summary for `"IGMP"` replies.
    pub const fn with_igmp(mut self, igmp: &'a LanIgmpSummarySnapshot) -> Self {
        self.igmp = Some(igmp);
        self
    }

    /// Attaches a WoL / ACD / ACL security summary for `"SECU"` replies.
    pub const fn with_secu(mut self, secu: &'a LanSecuSummarySnapshot) -> Self {
        self.secu = Some(secu);
        self
    }

    /// Attaches a fleet-beacon TX/RX summary for `"BEAC"` replies.
    pub const fn with_beacon(mut self, beacon: &'a LanBeaconSummarySnapshot) -> Self {
        self.beacon = Some(beacon);
        self
    }

    /// Attaches a DHCPv4 / Auto-IP lease summary for `"DHCP"` replies.
    pub const fn with_dhcp(mut self, dhcp: &'a LanDhcpSummarySnapshot) -> Self {
        self.dhcp = Some(dhcp);
        self
    }

    /// Attaches a unified node health summary for `"SUMM"` replies.
    pub const fn with_full_summary(mut self, summary: &'a LanFullSummarySnapshot) -> Self {
        self.full_summary = Some(summary);
        self
    }
}

/// Saturating counters recorded by [`UdpDiagResponder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct UdpDiagStats {
    /// Total `"PONG"` reply frames emitted in response to `"PING"` probes.
    pub ping_replies_sent: u32,
    /// Total `"NLH1"` health beacon reply frames emitted in response to `"HLTH"` probes.
    pub health_replies_sent: u32,
    /// Total `"NLP1"` fleet-peer summary reply frames emitted in response to `"PEER"` probes.
    pub peer_replies_sent: u32,
    /// Total `"NLS1"` LAN-stack counter snapshot reply frames emitted in response to `"STAT"`
    /// probes.
    pub stat_replies_sent: u32,
    /// Total `"NLL1"` LLDP neighbor-table summary reply frames emitted in response to `"LLDP"`
    /// probes.
    pub lldp_replies_sent: u32,
    /// Total `"NLT1"` clock-sync summary reply frames emitted in response to `"TIME"` probes.
    pub time_replies_sent: u32,
    /// Total `"NLM1"` mDNS peer-table summary reply frames emitted in response to `"MDNS"` probes.
    pub mdns_replies_sent: u32,
    /// Total `"NLA1"` ARP neighbor-table summary reply frames emitted in response to `"ARPS"`
    /// probes.
    pub arps_replies_sent: u32,
    /// Total `"NLI1"` IGMPv2 multicast group summary reply frames emitted in response to `"IGMP"`
    /// probes.
    pub igmp_replies_sent: u32,
    /// Total `"NLW1"` WoL / ACD / ACL security summary reply frames emitted in response to
    /// `"SECU"` probes.
    pub secu_replies_sent: u32,
    /// Total `"NLB1"` fleet-beacon TX/RX summary reply frames emitted in response to `"BEAC"`
    /// probes.
    pub beac_replies_sent: u32,
    /// Total `"NLD1"` DHCPv4 / Auto-IP lease summary reply frames emitted in response to `"DHCP"`
    /// probes.
    pub dhcp_replies_sent: u32,
    /// Total `"NLSU"` unified node health summary reply frames emitted in response to `"SUMM"`
    /// probes.
    pub summ_replies_sent: u32,
    /// Total 4-byte requests carrying an unrecognized diagnostic command.
    pub unknown_commands: u32,
    /// Total requests rejected due to invalid headers, addresses, ports, or payload lengths.
    pub malformed_requests: u32,
    /// Total replies aborted because the caller's output buffer was too small.
    pub buffer_too_small: u32,
}

impl UdpDiagStats {
    /// Returns zeroed diagnostic responder counters usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            ping_replies_sent: 0,
            health_replies_sent: 0,
            peer_replies_sent: 0,
            stat_replies_sent: 0,
            lldp_replies_sent: 0,
            time_replies_sent: 0,
            mdns_replies_sent: 0,
            arps_replies_sent: 0,
            igmp_replies_sent: 0,
            secu_replies_sent: 0,
            beac_replies_sent: 0,
            dhcp_replies_sent: 0,
            summ_replies_sent: 0,
            unknown_commands: 0,
            malformed_requests: 0,
            buffer_too_small: 0,
        }
    }

    /// Returns the saturating sum of all reply counters.
    pub const fn total_replies_sent(&self) -> u32 {
        self.ping_replies_sent
            .saturating_add(self.health_replies_sent)
            .saturating_add(self.peer_replies_sent)
            .saturating_add(self.stat_replies_sent)
            .saturating_add(self.lldp_replies_sent)
            .saturating_add(self.time_replies_sent)
            .saturating_add(self.mdns_replies_sent)
            .saturating_add(self.arps_replies_sent)
            .saturating_add(self.igmp_replies_sent)
            .saturating_add(self.secu_replies_sent)
            .saturating_add(self.beac_replies_sent)
            .saturating_add(self.dhcp_replies_sent)
            .saturating_add(self.summ_replies_sent)
    }
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`UdpDiagResponder::handle_ethernet_frame`],
/// [`UdpDiagResponder::handle_ethernet_frame_with_peers`],
/// [`UdpDiagResponder::handle_ethernet_frame_with_context`],
/// [`UdpDiagResponder::handle_ethernet_frame_full`], or
/// [`UdpDiagResponder::handle_ethernet_frame_with_diag_context`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UdpDiagRxEvent {
    /// Frame was not addressed to this responder, was self-originated, or the responder is disabled.
    Ignored,
    /// Encoded a unicast `"PONG"` reply frame of `len` bytes into `out[..len]`.
    PingReply(usize),
    /// Encoded a unicast `"NLH1"` health beacon reply frame of `len` bytes into `out[..len]`.
    HealthReply(usize),
    /// Encoded a unicast `"NLP1"` fleet-peer summary reply frame of `len` bytes into `out[..len]`.
    PeerReply(usize),
    /// Encoded a unicast `"NLS1"` LAN-stack counter snapshot reply frame of `len` bytes into
    /// `out[..len]`.
    StatReply(usize),
    /// Encoded a unicast `"NLL1"` LLDP neighbor-table summary reply frame of `len` bytes into
    /// `out[..len]`.
    LldpReply(usize),
    /// Encoded a unicast `"NLT1"` clock-sync summary reply frame of `len` bytes into `out[..len]`.
    TimeReply(usize),
    /// Encoded a unicast `"NLM1"` mDNS peer-table summary reply frame of `len` bytes into
    /// `out[..len]`.
    MdnsReply(usize),
    /// Encoded a unicast `"NLA1"` ARP neighbor-table summary reply frame of `len` bytes into
    /// `out[..len]`.
    ArpsReply(usize),
    /// Encoded a unicast `"NLI1"` IGMPv2 multicast group summary reply frame of `len` bytes into
    /// `out[..len]`.
    IgmpReply(usize),
    /// Encoded a unicast `"NLW1"` WoL / ACD / ACL security summary reply frame of `len` bytes into
    /// `out[..len]`.
    SecuReply(usize),
    /// Encoded a unicast `"NLB1"` fleet-beacon TX/RX summary reply frame of `len` bytes into
    /// `out[..len]`.
    BeacReply(usize),
    /// Encoded a unicast `"NLD1"` DHCPv4 / Auto-IP lease summary reply frame of `len` bytes into
    /// `out[..len]`.
    DhcpReply(usize),
    /// Encoded a unicast `"NLSU"` unified node health summary reply frame of `len` bytes into
    /// `out[..len]`.
    SummReply(usize),
    /// Received a valid 4-byte request carrying an unknown command.
    UnknownCommand,
    /// Received a request on this responder's port with invalid IPv4/UDP fields or payload length.
    Malformed,
}

/// Zero-allocation `#![no_std]` UDP diagnostic responder answering `"PING"`, `"HLTH"`, `"PEER"`,
/// `"STAT"`, `"LLDP"`, `"TIME"`, `"MDNS"`, `"ARPS"`, `"IGMP"`, `"SECU"`, `"BEAC"`, `"DHCP"`,
/// and `"SUMM"` requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpDiagResponder {
    port: u16,
    allow_broadcast: bool,
    ip_id: u16,
    stats: UdpDiagStats,
}

impl UdpDiagResponder {
    /// Creates a responder listening on UDP destination `port` with broadcast requests enabled.
    ///
    /// A `port` of `0` disables the responder so all incoming frames are ignored.
    pub const fn new(port: u16) -> Self {
        Self {
            port,
            allow_broadcast: true,
            ip_id: 0,
            stats: UdpDiagStats::zero(),
        }
    }

    /// Creates a responder listening on [`DEFAULT_UDP_DIAG_PORT`] (`5811`).
    pub const fn with_default_port() -> Self {
        Self::new(DEFAULT_UDP_DIAG_PORT)
    }

    /// Controls whether limited L2/L3 broadcast requests (`ff:ff:ff:ff:ff:ff` / `255.255.255.255`)
    /// are answered in addition to unicast requests.
    pub const fn with_allow_broadcast(mut self, allow: bool) -> Self {
        self.allow_broadcast = allow;
        self
    }

    /// Returns the configured UDP destination port (`0` when disabled).
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Returns `true` when limited broadcast diagnostic requests are accepted.
    pub const fn allows_broadcast(&self) -> bool {
        self.allow_broadcast
    }

    /// Returns a snapshot of cumulative responder statistics.
    pub const fn stats(&self) -> UdpDiagStats {
        self.stats
    }

    /// Resets all responder statistics counters to zero.
    pub fn reset_stats(&mut self) {
        self.stats = UdpDiagStats::zero();
    }

    /// Fast pre-filter returning `true` only when [`Self::port`] is non-zero and `frame` parses
    /// as a valid Ethernet II + IPv4 + UDP frame addressed to [`Self::port`].
    pub fn is_candidate_frame(&self, frame: &[u8]) -> bool {
        if self.port == 0 {
            return false;
        }
        match parse_eth_ipv4_udp(frame) {
            Ok(parsed) => parsed.udp.dst_port == self.port,
            Err(_) => false,
        }
    }

    /// Processes an untrusted incoming Ethernet II frame and writes any unicast reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_with_diag_context`] with
    /// `now_ms = health.captured_ms as u32` and all optional summaries unset.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        health: &LanHealthSnapshot,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        let ctx = UdpDiagContext::new(health);
        self.handle_ethernet_frame_with_diag_context(
            frame,
            local_mac,
            local_ip,
            health.captured_ms as u32,
            &ctx,
            out,
        )
    }

    /// Processes an untrusted incoming Ethernet II frame with an optional fleet-peer health
    /// summary and writes any unicast reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_with_diag_context`].
    #[allow(clippy::too_many_arguments)]
    pub fn handle_ethernet_frame_with_peers(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        now_ms: u32,
        health: &LanHealthSnapshot,
        fleet: Option<&LanHealthFleetSummary>,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        let ctx = UdpDiagContext {
            health,
            fleet,
            counters: None,
            lldp: None,
            time_sync: None,
            mdns: None,
            arp: None,
            igmp: None,
            secu: None,
            beacon: None,
            dhcp: None,
            full_summary: None,
        };
        self.handle_ethernet_frame_with_diag_context(frame, local_mac, local_ip, now_ms, &ctx, out)
    }

    /// Processes an untrusted incoming Ethernet II frame with optional fleet-peer health summary
    /// and LAN-stack counter snapshot context, writing any unicast reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_with_diag_context`].
    #[allow(clippy::too_many_arguments)]
    pub fn handle_ethernet_frame_with_context(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        now_ms: u32,
        health: &LanHealthSnapshot,
        fleet: Option<&LanHealthFleetSummary>,
        counters: Option<&LanStackCountersSnapshot>,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        let ctx = UdpDiagContext {
            health,
            fleet,
            counters,
            lldp: None,
            time_sync: None,
            mdns: None,
            arp: None,
            igmp: None,
            secu: None,
            beacon: None,
            dhcp: None,
            full_summary: None,
        };
        self.handle_ethernet_frame_with_diag_context(frame, local_mac, local_ip, now_ms, &ctx, out)
    }

    /// Processes an untrusted incoming Ethernet II frame with optional fleet-peer health summary,
    /// LAN-stack counter snapshot, and LLDP neighbor-table summary context, writing any unicast
    /// reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_with_diag_context`] with `time_sync = None`,
    /// `mdns = None`, `arp = None`, `igmp = None`, `secu = None`, `beacon = None`, `dhcp = None`,
    /// and `full_summary = None`.
    #[allow(clippy::too_many_arguments)]
    pub fn handle_ethernet_frame_full(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        now_ms: u32,
        health: &LanHealthSnapshot,
        fleet: Option<&LanHealthFleetSummary>,
        counters: Option<&LanStackCountersSnapshot>,
        lldp: Option<&LanLldpSummarySnapshot>,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        let ctx = UdpDiagContext {
            health,
            fleet,
            counters,
            lldp,
            time_sync: None,
            mdns: None,
            arp: None,
            igmp: None,
            secu: None,
            beacon: None,
            dhcp: None,
            full_summary: None,
        };
        self.handle_ethernet_frame_with_diag_context(frame, local_mac, local_ip, now_ms, &ctx, out)
    }

    /// Processes an untrusted incoming Ethernet II frame using [`UdpDiagContext`] and writes any
    /// unicast reply into `out`.
    ///
    /// Returns:
    /// - `Ok(UdpDiagRxEvent::Ignored)` when disabled, non-UDP, self-originated, or not addressed
    ///   to `(local_mac, local_ip)` (or limited broadcast when enabled).
    /// - `Ok(UdpDiagRxEvent::PingReply(len))` when a `"PONG"` reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::HealthReply(len))` when an `"NLH1"` health beacon reply was written
    ///   to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::PeerReply(len))` when an `"NLP1"` fleet-peer summary reply was
    ///   written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::StatReply(len))` when an `"NLS1"` LAN-stack counter snapshot reply
    ///   was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::LldpReply(len))` when an `"NLL1"` LLDP neighbor-table summary reply
    ///   was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::TimeReply(len))` when an `"NLT1"` clock-sync summary reply was
    ///   written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::MdnsReply(len))` when an `"NLM1"` mDNS peer-table summary reply was
    ///   written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::ArpsReply(len))` when an `"NLA1"` ARP neighbor-table summary reply
    ///   was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::IgmpReply(len))` when an `"NLI1"` IGMPv2 multicast group summary
    ///   reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::SecuReply(len))` when an `"NLW1"` WoL / ACD / ACL security summary
    ///   reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::BeacReply(len))` when an `"NLB1"` fleet-beacon TX/RX summary reply
    ///   was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::DhcpReply(len))` when an `"NLD1"` DHCPv4 / Auto-IP lease summary
    ///   reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::SummReply(len))` when an `"NLSU"` unified node health summary reply
    ///   was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::UnknownCommand)` for valid 4-byte payloads other than `"PING"`,
    ///   `"HLTH"`, `"PEER"`, `"STAT"`, `"LLDP"`, `"TIME"`, `"MDNS"`, `"ARPS"`, `"IGMP"`,
    ///   `"SECU"`, `"BEAC"`, `"DHCP"`, or `"SUMM"`.
    /// - `Ok(UdpDiagRxEvent::Malformed)` for fragmented packets, invalid source ports/IPs, or
    ///   non-4-byte payloads.
    /// - `Err(Status::BUFFER_TOO_SMALL)` when a valid reply does not fit in `out`.
    pub fn handle_ethernet_frame_with_diag_context(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        now_ms: u32,
        ctx: &UdpDiagContext<'_>,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        if self.port == 0 {
            return Ok(UdpDiagRxEvent::Ignored);
        }

        let Ok(parsed) = parse_eth_ipv4_udp(frame) else {
            return Ok(UdpDiagRxEvent::Ignored);
        };

        if parsed.eth.src_mac == local_mac || parsed.udp.dst_port != self.port {
            return Ok(UdpDiagRxEvent::Ignored);
        }

        let is_unicast = parsed.eth.dst_mac == local_mac && parsed.ipv4.dst_ip == local_ip;
        let is_broadcast = self.allow_broadcast
            && parsed.eth.dst_mac == MacAddr::BROADCAST
            && parsed.ipv4.dst_ip == Ipv4Addr::BROADCAST;
        if !is_unicast && !is_broadcast {
            return Ok(UdpDiagRxEvent::Ignored);
        }

        if (parsed.ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0
            || parsed.udp.src_port == 0
            || parsed.ipv4.src_ip == Ipv4Addr::UNSPECIFIED
            || parsed.ipv4.src_ip == Ipv4Addr::BROADCAST
            || is_ipv4_multicast(parsed.ipv4.src_ip)
        {
            self.stats.malformed_requests = self.stats.malformed_requests.saturating_add(1);
            return Ok(UdpDiagRxEvent::Malformed);
        }

        let health = ctx.health;

        if parsed.payload == UDP_DIAG_CMD_PING {
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &UDP_DIAG_REPLY_PONG, out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.ping_replies_sent = self.stats.ping_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::PingReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_HEALTH {
            let mut beacon = [0u8; LAN_HEALTH_BEACON_LEN];
            let beacon_len = encode_lan_health_beacon(health, &mut beacon)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &beacon[..beacon_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.health_replies_sent =
                        self.stats.health_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::HealthReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_PEER {
            let (summary, tracker_enabled) = match ctx.fleet {
                Some(s) => (*s, true),
                None => (LanHealthFleetSummary::zero(), false),
            };
            let mut buf = [0u8; LAN_FLEET_PEERS_WIRE_LEN];
            let payload_len = encode_lan_fleet_peers(&summary, now_ms, tracker_enabled, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.peer_replies_sent = self.stats.peer_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::PeerReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_STAT {
            let snapshot = match ctx.counters {
                Some(c) => *c,
                None => LanStackCountersSnapshot {
                    active_subsystems: health.active_subsystems,
                    now_ms,
                    link_flaps: 0,
                    arp_replies_sent: health.arp_replies_sent,
                    icmp_echo_replies_sent: health.icmp_echo_replies_sent,
                    sntp_replies_sent: health.sntp_replies_sent,
                    mdns_active_peers: u32::from(health.mdns_peers),
                    arp_active_neighbors: u32::from(health.arp_neighbors),
                    igmp_frames_sent: 0,
                    lldp_frames_sent: 0,
                    lldp_frames_accepted: 0,
                    wol_wakes_matched: health.wol_wakes_matched,
                    acd_conflicts_detected: health.acd_conflicts,
                    ptp_clock_updates: health.ptp_clock_updates,
                    beacon_tx_frames: health.beacon_tx_frames,
                    beacon_rx_accepted: health.beacon_rx_accepted,
                    acl_inspected: 0,
                    acl_denied: health.acl_denied,
                    diag_replies_sent: self.stats.total_replies_sent(),
                    malformed_frames: health.malformed_frames,
                },
            };
            let mut buf = [0u8; LAN_STACK_COUNTERS_WIRE_LEN];
            let payload_len = encode_lan_stack_counters(&snapshot, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.stat_replies_sent = self.stats.stat_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::StatReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_LLDP {
            let summary = match ctx.lldp {
                Some(s) => *s,
                None => LanLldpSummarySnapshot {
                    now_ms,
                    ..LanLldpSummarySnapshot::zero()
                },
            };
            let mut buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_lldp_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.lldp_replies_sent = self.stats.lldp_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::LldpReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_TIME {
            let summary = match ctx.time_sync {
                Some(s) => *s,
                None => fallback_time_sync_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_time_sync_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.time_replies_sent = self.stats.time_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::TimeReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_MDNS {
            let summary = match ctx.mdns {
                Some(s) => *s,
                None => fallback_mdns_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_MDNS_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_mdns_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.mdns_replies_sent = self.stats.mdns_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::MdnsReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_ARPS {
            let summary = match ctx.arp {
                Some(s) => *s,
                None => fallback_arp_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_ARP_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_arp_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.arps_replies_sent = self.stats.arps_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::ArpsReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_IGMP {
            let summary = match ctx.igmp {
                Some(s) => *s,
                None => fallback_igmp_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_igmp_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.igmp_replies_sent = self.stats.igmp_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::IgmpReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_SECU {
            let summary = match ctx.secu {
                Some(s) => *s,
                None => fallback_secu_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_SECU_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_secu_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.secu_replies_sent = self.stats.secu_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::SecuReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_BEAC {
            let summary = match ctx.beacon {
                Some(s) => *s,
                None => fallback_beacon_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_beacon_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.beac_replies_sent = self.stats.beac_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::BeacReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_DHCP {
            let summary = match ctx.dhcp {
                Some(s) => *s,
                None => fallback_dhcp_from_health(health, now_ms),
            };
            let mut buf = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_dhcp_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.dhcp_replies_sent = self.stats.dhcp_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::DhcpReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload == UDP_DIAG_CMD_SUMM {
            let summary = match ctx.full_summary {
                Some(s) => *s,
                None => LanFullSummarySnapshot::from_health(
                    health,
                    now_ms,
                    ms_to_secs_u32(health.captured_ms),
                    self.stats.total_replies_sent(),
                ),
            };
            let mut buf = [0u8; LAN_FULL_SUMMARY_WIRE_LEN];
            let payload_len = encode_lan_full_summary(&summary, &mut buf)?;
            let mut params = UdpFrameParams::new(
                local_mac,
                parsed.eth.src_mac,
                local_ip,
                parsed.ipv4.src_ip,
                self.port,
                parsed.udp.src_port,
            );
            params.identification = self.ip_id;
            match build_eth_ipv4_udp(&params, &buf[..payload_len], out) {
                Ok(len) => {
                    self.ip_id = self.ip_id.wrapping_add(1);
                    self.stats.summ_replies_sent = self.stats.summ_replies_sent.saturating_add(1);
                    Ok(UdpDiagRxEvent::SummReply(len))
                }
                Err(Status::BUFFER_TOO_SMALL) => {
                    self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                    Err(Status::BUFFER_TOO_SMALL)
                }
                Err(err) => Err(err),
            }
        } else if parsed.payload.len() == 4 {
            self.stats.unknown_commands = self.stats.unknown_commands.saturating_add(1);
            Ok(UdpDiagRxEvent::UnknownCommand)
        } else {
            self.stats.malformed_requests = self.stats.malformed_requests.saturating_add(1);
            Ok(UdpDiagRxEvent::Malformed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auto_ip::AutoIpMode;
    use crate::dhcpv4_client::Dhcpv4Lease;
    use crate::frame::{ETHERNET_HEADER_LEN, IPV4_MIN_HEADER_LEN, Ipv4Header, encode_udp_ipv4};
    use crate::health::{
        LAN_HEALTH_BEACON_MAGIC, LAN_SUBSYSTEM_ARP, LAN_SUBSYSTEM_AUTO_IP, LAN_SUBSYSTEM_ICMP,
        LAN_SUBSYSTEM_MDNS, LAN_SUBSYSTEM_UDP_DIAG, LanHealthBeacon, LanHealthVerdict,
        decode_lan_health_beacon,
    };
    use crate::icmp::internet_checksum;

    const LOCAL_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const PEER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    const OTHER_MAC: MacAddr = MacAddr::new([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]);
    const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 77);
    const OTHER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 99);

    fn sample_health() -> LanHealthSnapshot {
        let lease = Dhcpv4Lease {
            assigned_ip: LOCAL_IP,
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: None,
            lease_secs: 3_600,
            obtained_ms: 1_000,
            t1_renew_ms: 1_801_000,
            t2_rebind_ms: 3_151_000,
            expires_ms: 3_601_000,
        };
        let mut snap = LanHealthSnapshot::zero();
        snap.captured_ms = 12_345;
        snap.active_subsystems = LAN_SUBSYSTEM_AUTO_IP
            | LAN_SUBSYSTEM_ARP
            | LAN_SUBSYSTEM_ICMP
            | LAN_SUBSYSTEM_MDNS
            | LAN_SUBSYSTEM_UDP_DIAG;
        snap.link_up = true;
        snap.active_ip = Some(LOCAL_IP);
        snap.auto_ip_mode = AutoIpMode::DhcpBound(lease);
        snap.arp_neighbors = 3;
        snap.mdns_peers = 2;
        snap.verdict = snap.classify_verdict();
        snap
    }

    #[allow(clippy::too_many_arguments)]
    fn build_req(
        src_mac: MacAddr,
        dst_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        payload: &[u8],
        out: &mut [u8],
    ) -> usize {
        let params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port);
        build_eth_ipv4_udp(&params, payload, out).unwrap()
    }

    #[test]
    fn const_constructors_accessors_and_reset_stats() {
        const RESP_DEFAULT: UdpDiagResponder = UdpDiagResponder::with_default_port();
        const RESP_NO_BCAST: UdpDiagResponder =
            UdpDiagResponder::new(6000).with_allow_broadcast(false);
        const ZERO_STATS: UdpDiagStats = UdpDiagStats::zero();

        assert_eq!(DEFAULT_UDP_DIAG_PORT, 5811);
        assert_eq!(UDP_DIAG_PING_REPLY_FRAME_LEN, 46);
        assert_eq!(UDP_DIAG_HEALTH_REPLY_FRAME_LEN, 106);

        assert_eq!(RESP_DEFAULT.port(), DEFAULT_UDP_DIAG_PORT);
        assert!(RESP_DEFAULT.allows_broadcast());
        assert_eq!(RESP_DEFAULT.stats(), ZERO_STATS);
        assert_eq!(ZERO_STATS, UdpDiagStats::default());
        assert_eq!(ZERO_STATS.total_replies_sent(), 0);

        assert_eq!(RESP_NO_BCAST.port(), 6000);
        assert!(!RESP_NO_BCAST.allows_broadcast());

        let mut resp = RESP_DEFAULT;
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];
        let len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            40_000,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(&req[..len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN))
        );
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().total_replies_sent(), 1);
        resp.reset_stats();
        assert_eq!(resp.stats(), UdpDiagStats::zero());
    }

    #[test]
    fn ping_and_health_unicast_roundtrip() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. PING -> PONG
        let ping_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            41_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..ping_len]));
        let ev = resp
            .handle_ethernet_frame(&req[..ping_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN));

        let parsed_pong = parse_eth_ipv4_udp(&out[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_pong.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed_pong.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_pong.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed_pong.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_pong.ipv4.identification, 0);
        assert_eq!(parsed_pong.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed_pong.udp.dst_port, 41_001);
        assert_eq!(parsed_pong.payload, &UDP_DIAG_REPLY_PONG);

        // 2. HLTH -> 64-byte NLH1 beacon
        let hlth_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            41_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_HEALTH,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..hlth_len]));
        let ev = resp
            .handle_ethernet_frame(&req[..hlth_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(
            ev,
            UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN)
        );

        let parsed_hlth = parse_eth_ipv4_udp(&out[..UDP_DIAG_HEALTH_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_hlth.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed_hlth.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_hlth.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed_hlth.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_hlth.ipv4.identification, 1);
        assert_eq!(parsed_hlth.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed_hlth.udp.dst_port, 41_002);
        assert_eq!(parsed_hlth.payload.len(), LAN_HEALTH_BEACON_LEN);
        assert_eq!(&parsed_hlth.payload[..4], &LAN_HEALTH_BEACON_MAGIC);

        let decoded = decode_lan_health_beacon(parsed_hlth.payload).unwrap();
        assert_eq!(decoded, LanHealthBeacon::from_snapshot(&snap));
        assert_eq!(decoded.verdict, LanHealthVerdict::Ready);
        assert_eq!(decoded.active_ip, Some(LOCAL_IP));
        assert_eq!(decoded.captured_ms, 12_345);
        assert_eq!(decoded.arp_neighbors, 3);
        assert_eq!(decoded.mdns_peers, 2);

        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().total_replies_sent(), 2);
        assert_eq!(resp.stats().unknown_commands, 0);
        assert_eq!(resp.stats().malformed_requests, 0);
        assert_eq!(resp.stats().buffer_too_small, 0);
    }

    #[test]
    fn broadcast_allowed_vs_disallowed() {
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            42_000,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );

        let mut allowed = UdpDiagResponder::with_default_port();
        let ev = allowed
            .handle_ethernet_frame(&req[..bcast_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.payload, &UDP_DIAG_REPLY_PONG);

        let mut disallowed = UdpDiagResponder::with_default_port().with_allow_broadcast(false);
        let ev = disallowed
            .handle_ethernet_frame(&req[..bcast_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::Ignored);
        assert_eq!(disallowed.stats(), UdpDiagStats::zero());
    }

    #[test]
    fn ignored_frames_port_zero_self_mac_wrong_port_wrong_dst_and_non_udp() {
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // Port 0 disabled.
        let mut disabled = UdpDiagResponder::new(0);
        let valid_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            40_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert!(!disabled.is_candidate_frame(&req[..valid_len]));
        assert_eq!(
            disabled.handle_ethernet_frame(&req[..valid_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Ignored)
        );
        assert_eq!(disabled.stats(), UdpDiagStats::zero());

        let mut resp = UdpDiagResponder::with_default_port();

        // Non-UDP / truncated frame.
        assert!(!resp.is_candidate_frame(&[0u8; 10]));
        assert_eq!(
            resp.handle_ethernet_frame(&[0u8; 10], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Ignored)
        );

        // Self-MAC frame.
        let self_len = build_req(
            LOCAL_MAC,
            LOCAL_MAC,
            LOCAL_IP,
            LOCAL_IP,
            40_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(&req[..self_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Ignored)
        );

        // Wrong destination port.
        let wrong_port_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            40_003,
            DEFAULT_UDP_DIAG_PORT + 1,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert!(!resp.is_candidate_frame(&req[..wrong_port_len]));
        assert_eq!(
            resp.handle_ethernet_frame(
                &req[..wrong_port_len],
                LOCAL_MAC,
                LOCAL_IP,
                &snap,
                &mut out
            ),
            Ok(UdpDiagRxEvent::Ignored)
        );

        // Wrong destination MAC.
        let wrong_mac_len = build_req(
            PEER_MAC,
            OTHER_MAC,
            PEER_IP,
            LOCAL_IP,
            40_004,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(&req[..wrong_mac_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Ignored)
        );

        // Wrong destination IP (including mixed unicast MAC + broadcast IP).
        let wrong_ip_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            OTHER_IP,
            40_005,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(&req[..wrong_ip_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Ignored)
        );
        let mixed_bcast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            40_006,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(
                &req[..mixed_bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &snap,
                &mut out
            ),
            Ok(UdpDiagRxEvent::Ignored)
        );

        assert_eq!(resp.stats(), UdpDiagStats::zero());
    }

    #[test]
    fn malformed_headers_unknown_commands_and_bad_payload_lengths() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Fragmented IPv4 packet (MF bit or non-zero fragment offset).
        for frag_word in [0x2000u16, 0x0001u16] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                43_000,
                DEFAULT_UDP_DIAG_PORT,
                &UDP_DIAG_CMD_PING,
                &mut req,
            );
            let ip_start = ETHERNET_HEADER_LEN;
            let ip_end = ip_start + IPV4_MIN_HEADER_LEN;
            req[ip_start + 6..ip_start + 8].copy_from_slice(&frag_word.to_be_bytes());
            req[ip_start + 10] = 0;
            req[ip_start + 11] = 0;
            let csum = internet_checksum(&req[ip_start..ip_end]).to_be_bytes();
            req[ip_start + 10] = csum[0];
            req[ip_start + 11] = csum[1];
            // Sanity check header still parses with updated checksum.
            let (hdr, _) = Ipv4Header::parse(&req[ip_start..len]).unwrap();
            assert_eq!(hdr.flags_frag_offset, frag_word);
            let _ = encode_udp_ipv4(
                PEER_IP,
                LOCAL_IP,
                43_000,
                DEFAULT_UDP_DIAG_PORT,
                &UDP_DIAG_CMD_PING,
                &mut req[ip_end..len],
            )
            .unwrap();
            assert_eq!(
                resp.handle_ethernet_frame(&req[..len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
                Ok(UdpDiagRxEvent::Malformed)
            );
        }

        // 2. Source port 0.
        let src_port_zero = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            0,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(&req[..src_port_zero], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
            Ok(UdpDiagRxEvent::Malformed)
        );

        // 3. Invalid source IPs: UNSPECIFIED, BROADCAST, multicast.
        for bad_src in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
            Ipv4Addr::new(224, 0, 0, 1),
            Ipv4Addr::new(239, 255, 255, 250),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                bad_src,
                LOCAL_IP,
                43_001,
                DEFAULT_UDP_DIAG_PORT,
                &UDP_DIAG_CMD_PING,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame(&req[..len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
                Ok(UdpDiagRxEvent::Malformed)
            );
        }

        // 4. Non-4-byte payloads (empty, 3 bytes, 5 bytes) -> Malformed.
        for payload in [&b""[..], &b"PIN"[..], &b"PING!"[..]] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                43_002,
                DEFAULT_UDP_DIAG_PORT,
                payload,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame(&req[..len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
                Ok(UdpDiagRxEvent::Malformed)
            );
        }

        // 5. Unknown 4-byte commands -> UnknownCommand.
        for cmd in [b"INFO", b"ping", b"PONG"] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                43_003,
                DEFAULT_UDP_DIAG_PORT,
                cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame(&req[..len], LOCAL_MAC, LOCAL_IP, &snap, &mut out),
                Ok(UdpDiagRxEvent::UnknownCommand)
            );
        }

        assert_eq!(resp.stats().malformed_requests, 10);
        assert_eq!(resp.stats().unknown_commands, 3);
        assert_eq!(resp.stats().total_replies_sent(), 0);
    }

    #[test]
    fn buffer_too_small_increments_counter_without_advancing_replies() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let mut req = [0u8; 128];
        let mut small = [0u8; UDP_DIAG_HEALTH_REPLY_FRAME_LEN];

        let ping_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            44_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(
                &req[..ping_len],
                LOCAL_MAC,
                LOCAL_IP,
                &snap,
                &mut small[..UDP_DIAG_PING_REPLY_FRAME_LEN - 1],
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().buffer_too_small, 1);
        assert_eq!(resp.stats().ping_replies_sent, 0);

        let hlth_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            44_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_HEALTH,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame(
                &req[..hlth_len],
                LOCAL_MAC,
                LOCAL_IP,
                &snap,
                &mut small[..UDP_DIAG_HEALTH_REPLY_FRAME_LEN - 1],
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().buffer_too_small, 2);
        assert_eq!(resp.stats().health_replies_sent, 0);

        // Exact-size buffer succeeds and starts at ip_id == 0 because failed writes did not advance it.
        assert_eq!(
            resp.handle_ethernet_frame(
                &req[..hlth_len],
                LOCAL_MAC,
                LOCAL_IP,
                &snap,
                &mut small[..UDP_DIAG_HEALTH_REPLY_FRAME_LEN],
            ),
            Ok(UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN))
        );
        let parsed = parse_eth_ipv4_udp(&small[..UDP_DIAG_HEALTH_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().buffer_too_small, 2);
    }

    #[test]
    fn nlp1_fleet_peers_wire_encode_decode_roundtrip_and_rejections() {
        assert_eq!(LAN_FLEET_PEERS_WIRE_LEN, 48);
        assert_eq!(UDP_DIAG_PEER_REPLY_FRAME_LEN, 90);
        assert_eq!(LAN_FLEET_PEERS_MAGIC, *b"NLP1");
        assert_eq!(LAN_FLEET_PEERS_VERSION, 1);
        assert_eq!(LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED, 1);

        let summary = LanHealthFleetSummary {
            total_peers: 7,
            ready_peers: 3,
            degraded_peers: 2,
            faulted_peers: 1,
            stale_peers: 1,
            ptp_locked_peers: 4,
            total_acd_conflicts: 0x0102_0304,
            total_acl_denied: 0x0506_0708,
            total_malformed_frames: 0x090A_0B0C,
            max_abs_ptp_offset_us: 0x1122_3344_5566_7788,
        };
        let mut buf = [0u8; LAN_FLEET_PEERS_WIRE_LEN];

        // Buffer too small rejected.
        assert_eq!(
            encode_lan_fleet_peers(
                &summary,
                0xAABB_CCDD,
                true,
                &mut buf[..LAN_FLEET_PEERS_WIRE_LEN - 1],
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Round-trip with tracker_enabled == true and exact byte layout checks.
        let n = encode_lan_fleet_peers(&summary, 0xAABB_CCDD, true, &mut buf).unwrap();
        assert_eq!(n, LAN_FLEET_PEERS_WIRE_LEN);
        assert_eq!(&buf[0..4], b"NLP1");
        assert_eq!(buf[4], 1);
        assert_eq!(buf[5], LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED);
        assert_eq!(&buf[6..8], &7u16.to_le_bytes());
        assert_eq!(&buf[8..10], &3u16.to_le_bytes());
        assert_eq!(&buf[10..12], &2u16.to_le_bytes());
        assert_eq!(&buf[12..14], &1u16.to_le_bytes());
        assert_eq!(&buf[14..16], &1u16.to_le_bytes());
        assert_eq!(&buf[16..18], &4u16.to_le_bytes());
        assert_eq!(&buf[18..20], &[0, 0]);
        assert_eq!(&buf[20..24], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&buf[24..28], &0x0506_0708u32.to_le_bytes());
        assert_eq!(&buf[28..32], &0x090A_0B0Cu32.to_le_bytes());
        assert_eq!(&buf[32..40], &0x1122_3344_5566_7788u64.to_le_bytes());
        assert_eq!(&buf[40..44], &0xAABB_CCDDu32.to_le_bytes());
        assert_eq!(&buf[44..48], &crc32c(&buf[..44]).to_le_bytes());

        let decoded = decode_lan_fleet_peers(&buf).unwrap();
        assert_eq!(
            decoded,
            LanFleetPeersWire {
                tracker_enabled: true,
                now_ms: 0xAABB_CCDD,
                summary,
            }
        );

        // Round-trip with tracker_enabled == false and zeroed summary.
        let zero_summary = LanHealthFleetSummary::zero();
        let n_off = encode_lan_fleet_peers(&zero_summary, 42, false, &mut buf).unwrap();
        assert_eq!(n_off, LAN_FLEET_PEERS_WIRE_LEN);
        assert_eq!(buf[5], 0);
        let decoded_off = decode_lan_fleet_peers(&buf).unwrap();
        assert_eq!(
            decoded_off,
            LanFleetPeersWire {
                tracker_enabled: false,
                now_ms: 42,
                summary: zero_summary,
            }
        );

        // Re-encode valid payload to test every fail-closed rejection path.
        let _ = encode_lan_fleet_peers(&summary, 9_000, true, &mut buf).unwrap();

        // 1. Bad lengths (short and long).
        assert_eq!(
            decode_lan_fleet_peers(&buf[..LAN_FLEET_PEERS_WIRE_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut long_buf = [0u8; LAN_FLEET_PEERS_WIRE_LEN + 1];
        long_buf[..LAN_FLEET_PEERS_WIRE_LEN].copy_from_slice(&buf);
        assert_eq!(
            decode_lan_fleet_peers(&long_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // 2. Bad magic (even with recomputed CRC).
        let mut bad_magic = buf;
        bad_magic[3] = b'2';
        let crc = crc32c(&bad_magic[..44]).to_le_bytes();
        bad_magic[44..48].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_fleet_peers(&bad_magic),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. Bad version (even with recomputed CRC).
        let mut bad_ver = buf;
        bad_ver[4] = 2;
        let crc = crc32c(&bad_ver[..44]).to_le_bytes();
        bad_ver[44..48].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_fleet_peers(&bad_ver),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. Non-zero reserved flag bits (even with recomputed CRC).
        for flag_bit in [0x02u8, 0x80u8, 0xFFu8] {
            let mut bad_flags = buf;
            bad_flags[5] |= flag_bit;
            let crc = crc32c(&bad_flags[..44]).to_le_bytes();
            bad_flags[44..48].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_fleet_peers(&bad_flags),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 5. Non-zero reserved bytes [18..20] (even with recomputed CRC).
        for idx in [18usize, 19usize] {
            let mut bad_res = buf;
            bad_res[idx] = 1;
            let crc = crc32c(&bad_res[..44]).to_le_bytes();
            bad_res[44..48].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_fleet_peers(&bad_res),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 6. CRC-32C mismatch (bit flip in body and in CRC).
        let mut bad_body_crc = buf;
        bad_body_crc[32] ^= 0x01;
        assert_eq!(
            decode_lan_fleet_peers(&bad_body_crc),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut bad_tail_crc = buf;
        bad_tail_crc[47] ^= 0x80;
        assert_eq!(
            decode_lan_fleet_peers(&bad_tail_crc),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn peer_unicast_broadcast_none_and_buffer_too_small() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let fleet = LanHealthFleetSummary {
            total_peers: 4,
            ready_peers: 1,
            degraded_peers: 1,
            faulted_peers: 1,
            stale_peers: 1,
            ptp_locked_peers: 2,
            total_acd_conflicts: 3,
            total_acl_denied: 5,
            total_malformed_frames: 7,
            max_abs_ptp_offset_us: 9_876_543_210,
        };
        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast PEER with Some(&fleet) -> PeerReply(90), tracker_enabled == true.
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            45_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PEER,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ev = resp
            .handle_ethernet_frame_with_peers(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &snap,
                Some(&fleet),
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_PEER_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 45_001);
        assert_eq!(parsed.payload.len(), LAN_FLEET_PEERS_WIRE_LEN);
        let decoded = decode_lan_fleet_peers(parsed.payload).unwrap();
        assert_eq!(
            decoded,
            LanFleetPeersWire {
                tracker_enabled: true,
                now_ms: 55_555,
                summary: fleet,
            }
        );

        // 2. Broadcast PEER with fleet = None -> PeerReply(90), tracker_enabled == false, zeroed summary.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            45_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PEER,
            &mut req,
        );
        let ev = resp
            .handle_ethernet_frame_with_peers(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                66_666,
                &snap,
                None,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN));
        let parsed_bcast = parse_eth_ipv4_udp(&out[..UDP_DIAG_PEER_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_bcast.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_bcast.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_bcast.ipv4.identification, 1);
        assert_eq!(parsed_bcast.udp.dst_port, 45_002);
        let decoded_none = decode_lan_fleet_peers(parsed_bcast.payload).unwrap();
        assert_eq!(
            decoded_none,
            LanFleetPeersWire {
                tracker_enabled: false,
                now_ms: 66_666,
                summary: LanHealthFleetSummary::zero(),
            }
        );

        // 3. Backwards-compatible handle_ethernet_frame delegates with health.captured_ms and None.
        let ev_compat = resp
            .handle_ethernet_frame(&req[..bcast_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN)
        );
        let parsed_compat = parse_eth_ipv4_udp(&out[..UDP_DIAG_PEER_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_compat.ipv4.identification, 2);
        let decoded_compat = decode_lan_fleet_peers(parsed_compat.payload).unwrap();
        assert_eq!(
            decoded_compat,
            LanFleetPeersWire {
                tracker_enabled: false,
                now_ms: snap.captured_ms as u32,
                summary: LanHealthFleetSummary::zero(),
            }
        );

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing peer_replies_sent or ip_id.
        let mut small = [0u8; UDP_DIAG_PEER_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_peers(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_777,
                &snap,
                Some(&fleet),
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().peer_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // Also mix in PING and HLTH to verify total_replies_sent() sums all three counters.
        let ping_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            45_003,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame_with_peers(
                &req[..ping_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_778,
                &snap,
                Some(&fleet),
                &mut out,
            ),
            Ok(UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN))
        );
        // Verify ip_id continued at 3 (not skipped by the failed BUFFER_TOO_SMALL call).
        let parsed_ping = parse_eth_ipv4_udp(&out[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_ping.ipv4.identification, 3);

        let hlth_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            45_004,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_HEALTH,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame_with_peers(
                &req[..hlth_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_779,
                &snap,
                Some(&fleet),
                &mut out,
            ),
            Ok(UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN))
        );
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 3);
        assert_eq!(resp.stats().stat_replies_sent, 0);
        assert_eq!(resp.stats().total_replies_sent(), 5);
    }

    #[test]
    fn nls1_stack_counters_wire_encode_decode_roundtrip_and_rejections() {
        const ZERO_SNAP: LanStackCountersSnapshot = LanStackCountersSnapshot::zero();
        assert_eq!(ZERO_SNAP, LanStackCountersSnapshot::default());
        assert_eq!(UDP_DIAG_CMD_STAT, *b"STAT");
        assert_eq!(LAN_STACK_COUNTERS_MAGIC, *b"NLS1");
        assert_eq!(LAN_STACK_COUNTERS_VERSION, 1);
        assert_eq!(LAN_STACK_COUNTERS_WIRE_LEN, 88);
        assert_eq!(UDP_DIAG_STAT_REPLY_FRAME_LEN, 130);

        let counters = LanStackCountersSnapshot {
            active_subsystems: 0xA55A,
            now_ms: 0x0102_0304,
            link_flaps: 0x0506_0708,
            arp_replies_sent: 0x090A_0B0C,
            icmp_echo_replies_sent: 0x0D0E_0F10,
            sntp_replies_sent: 0x1112_1314,
            mdns_active_peers: 0x1516_1718,
            arp_active_neighbors: 0x191A_1B1C,
            igmp_frames_sent: 0x1D1E_1F20,
            lldp_frames_sent: 0x2122_2324,
            lldp_frames_accepted: 0x2526_2728,
            wol_wakes_matched: 0x292A_2B2C,
            acd_conflicts_detected: 0x2D2E_2F30,
            ptp_clock_updates: 0x3132_3334,
            beacon_tx_frames: 0x3536_3738,
            beacon_rx_accepted: 0x393A_3B3C,
            acl_inspected: 0x3D3E_3F40,
            acl_denied: 0x4142_4344,
            diag_replies_sent: 0x4546_4748,
            malformed_frames: 0x494A_4B4C,
        };
        let mut buf = [0u8; LAN_STACK_COUNTERS_WIRE_LEN];

        // Buffer too small rejected.
        assert_eq!(
            encode_lan_stack_counters(&counters, &mut buf[..LAN_STACK_COUNTERS_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Exact byte layout verification + round-trip.
        let n = encode_lan_stack_counters(&counters, &mut buf).unwrap();
        assert_eq!(n, LAN_STACK_COUNTERS_WIRE_LEN);
        assert_eq!(&buf[0..4], b"NLS1");
        assert_eq!(buf[4], 1);
        assert_eq!(buf[5], 0);
        assert_eq!(&buf[6..8], &0xA55Au16.to_le_bytes());
        assert_eq!(&buf[8..12], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&buf[12..16], &0x0506_0708u32.to_le_bytes());
        assert_eq!(&buf[16..20], &0x090A_0B0Cu32.to_le_bytes());
        assert_eq!(&buf[20..24], &0x0D0E_0F10u32.to_le_bytes());
        assert_eq!(&buf[24..28], &0x1112_1314u32.to_le_bytes());
        assert_eq!(&buf[28..32], &0x1516_1718u32.to_le_bytes());
        assert_eq!(&buf[32..36], &0x191A_1B1Cu32.to_le_bytes());
        assert_eq!(&buf[36..40], &0x1D1E_1F20u32.to_le_bytes());
        assert_eq!(&buf[40..44], &0x2122_2324u32.to_le_bytes());
        assert_eq!(&buf[44..48], &0x2526_2728u32.to_le_bytes());
        assert_eq!(&buf[48..52], &0x292A_2B2Cu32.to_le_bytes());
        assert_eq!(&buf[52..56], &0x2D2E_2F30u32.to_le_bytes());
        assert_eq!(&buf[56..60], &0x3132_3334u32.to_le_bytes());
        assert_eq!(&buf[60..64], &0x3536_3738u32.to_le_bytes());
        assert_eq!(&buf[64..68], &0x393A_3B3Cu32.to_le_bytes());
        assert_eq!(&buf[68..72], &0x3D3E_3F40u32.to_le_bytes());
        assert_eq!(&buf[72..76], &0x4142_4344u32.to_le_bytes());
        assert_eq!(&buf[76..80], &0x4546_4748u32.to_le_bytes());
        assert_eq!(&buf[80..84], &0x494A_4B4Cu32.to_le_bytes());
        assert_eq!(&buf[84..88], &crc32c(&buf[..84]).to_le_bytes());

        let decoded = decode_lan_stack_counters(&buf).unwrap();
        assert_eq!(decoded, counters);

        // Zeroed snapshot round-trip.
        let mut zero_buf = [0u8; LAN_STACK_COUNTERS_WIRE_LEN];
        assert_eq!(
            encode_lan_stack_counters(&ZERO_SNAP, &mut zero_buf),
            Ok(LAN_STACK_COUNTERS_WIRE_LEN)
        );
        assert_eq!(decode_lan_stack_counters(&zero_buf), Ok(ZERO_SNAP));

        // 1. Bad lengths (short and long).
        assert_eq!(
            decode_lan_stack_counters(&buf[..LAN_STACK_COUNTERS_WIRE_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut long_buf = [0u8; LAN_STACK_COUNTERS_WIRE_LEN + 1];
        long_buf[..LAN_STACK_COUNTERS_WIRE_LEN].copy_from_slice(&buf);
        assert_eq!(
            decode_lan_stack_counters(&long_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // 2. Bad magic (even with recomputed CRC).
        let mut bad_magic = buf;
        bad_magic[3] = b'2';
        let crc = crc32c(&bad_magic[..84]).to_le_bytes();
        bad_magic[84..88].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_stack_counters(&bad_magic),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. Bad version (even with recomputed CRC).
        let mut bad_ver = buf;
        bad_ver[4] = 2;
        let crc = crc32c(&bad_ver[..84]).to_le_bytes();
        bad_ver[84..88].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_stack_counters(&bad_ver),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. Non-zero reserved byte [5] (even with recomputed CRC).
        for byte in [0x01u8, 0x80u8, 0xFFu8] {
            let mut bad_res = buf;
            bad_res[5] = byte;
            let crc = crc32c(&bad_res[..84]).to_le_bytes();
            bad_res[84..88].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_stack_counters(&bad_res),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 5. CRC-32C mismatch (bit flip in body and in trailing CRC).
        let mut bad_body_crc = buf;
        bad_body_crc[40] ^= 0x01;
        assert_eq!(
            decode_lan_stack_counters(&bad_body_crc),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut bad_tail_crc = buf;
        bad_tail_crc[87] ^= 0x80;
        assert_eq!(
            decode_lan_stack_counters(&bad_tail_crc),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn stat_unicast_broadcast_fallback_and_buffer_too_small() {
        let mut resp = UdpDiagResponder::with_default_port();
        let mut snap = sample_health();
        snap.arp_replies_sent = 11;
        snap.icmp_echo_replies_sent = 12;
        snap.sntp_replies_sent = 13;
        snap.wol_wakes_matched = 14;
        snap.acd_conflicts = 15;
        snap.ptp_clock_updates = 16;
        snap.beacon_tx_frames = 17;
        snap.beacon_rx_accepted = 18;
        snap.acl_denied = 19;
        snap.malformed_frames = 20;

        let explicit_counters = LanStackCountersSnapshot {
            active_subsystems: snap.active_subsystems,
            now_ms: 88_888,
            link_flaps: 3,
            arp_replies_sent: 101,
            icmp_echo_replies_sent: 102,
            sntp_replies_sent: 103,
            mdns_active_peers: 4,
            arp_active_neighbors: 5,
            igmp_frames_sent: 6,
            lldp_frames_sent: 7,
            lldp_frames_accepted: 8,
            wol_wakes_matched: 9,
            acd_conflicts_detected: 10,
            ptp_clock_updates: 11,
            beacon_tx_frames: 12,
            beacon_rx_accepted: 13,
            acl_inspected: 200,
            acl_denied: 14,
            diag_replies_sent: 15,
            malformed_frames: 16,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast STAT with Some(&explicit_counters) -> StatReply(130).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            46_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_STAT,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ev = resp
            .handle_ethernet_frame_with_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                88_888,
                &snap,
                None,
                Some(&explicit_counters),
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_STAT_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 46_001);
        assert_eq!(parsed.payload.len(), LAN_STACK_COUNTERS_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_STACK_COUNTERS_MAGIC);
        assert_eq!(
            decode_lan_stack_counters(parsed.payload).unwrap(),
            explicit_counters
        );

        // 2. Broadcast STAT with counters = None -> fallback populated from health + prior total_replies_sent (1).
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            46_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_STAT,
            &mut req,
        );
        let ev = resp
            .handle_ethernet_frame_with_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                99_999,
                &snap,
                None,
                None,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN));
        let parsed_bcast = parse_eth_ipv4_udp(&out[..UDP_DIAG_STAT_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_bcast.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_bcast.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_bcast.ipv4.identification, 1);
        assert_eq!(parsed_bcast.udp.dst_port, 46_002);
        let decoded_fallback = decode_lan_stack_counters(parsed_bcast.payload).unwrap();
        assert_eq!(
            decoded_fallback,
            LanStackCountersSnapshot {
                active_subsystems: snap.active_subsystems,
                now_ms: 99_999,
                link_flaps: 0,
                arp_replies_sent: 11,
                icmp_echo_replies_sent: 12,
                sntp_replies_sent: 13,
                mdns_active_peers: 2,
                arp_active_neighbors: 3,
                igmp_frames_sent: 0,
                lldp_frames_sent: 0,
                lldp_frames_accepted: 0,
                wol_wakes_matched: 14,
                acd_conflicts_detected: 15,
                ptp_clock_updates: 16,
                beacon_tx_frames: 17,
                beacon_rx_accepted: 18,
                acl_inspected: 0,
                acl_denied: 19,
                diag_replies_sent: 1,
                malformed_frames: 20,
            }
        );

        // 3. Backwards-compatible handle_ethernet_frame delegates STAT via fallback (now_ms = snap.captured_ms, diag_replies_sent = 2).
        let ev_compat = resp
            .handle_ethernet_frame(&req[..unicast_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN)
        );
        let parsed_compat = parse_eth_ipv4_udp(&out[..UDP_DIAG_STAT_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_compat.ipv4.identification, 2);
        let decoded_compat = decode_lan_stack_counters(parsed_compat.payload).unwrap();
        assert_eq!(decoded_compat.now_ms, snap.captured_ms as u32);
        assert_eq!(decoded_compat.diag_replies_sent, 2);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing stat_replies_sent or ip_id.
        let mut small = [0u8; UDP_DIAG_STAT_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                100_000,
                &snap,
                None,
                Some(&explicit_counters),
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().stat_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. Mix PING, HLTH, PEER, and STAT to verify total_replies_sent() sums all four counters
        //    and ip_id continued at 3 without skipping.
        let ping_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            46_003,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PING,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame_with_context(
                &req[..ping_len],
                LOCAL_MAC,
                LOCAL_IP,
                100_001,
                &snap,
                None,
                Some(&explicit_counters),
                &mut out,
            ),
            Ok(UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN))
        );
        let parsed_ping = parse_eth_ipv4_udp(&out[..UDP_DIAG_PING_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_ping.ipv4.identification, 3);

        let hlth_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            46_004,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_HEALTH,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame_with_context(
                &req[..hlth_len],
                LOCAL_MAC,
                LOCAL_IP,
                100_002,
                &snap,
                None,
                Some(&explicit_counters),
                &mut out,
            ),
            Ok(UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN))
        );

        let peer_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            46_005,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_PEER,
            &mut req,
        );
        assert_eq!(
            resp.handle_ethernet_frame_with_context(
                &req[..peer_len],
                LOCAL_MAC,
                LOCAL_IP,
                100_003,
                &snap,
                None,
                Some(&explicit_counters),
                &mut out,
            ),
            Ok(UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN))
        );

        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 3);
        assert_eq!(resp.stats().lldp_replies_sent, 0);
        assert_eq!(resp.stats().total_replies_sent(), 6);
    }

    #[test]
    fn nll1_lldp_summary_wire_encode_decode_roundtrip_truncation_and_rejections() {
        use crate::lldp::{LLDP_CHASSIS_SUBTYPE_MAC, LLDP_PORT_SUBTYPE_IF_NAME, build_lldp_frame};

        const ZERO_SNAP: LanLldpSummarySnapshot = LanLldpSummarySnapshot::zero();
        assert_eq!(ZERO_SNAP, LanLldpSummarySnapshot::default());
        assert_eq!(UDP_DIAG_CMD_LLDP, *b"LLDP");
        assert_eq!(LAN_LLDP_SUMMARY_MAGIC, *b"NLL1");
        assert_eq!(LAN_LLDP_SUMMARY_VERSION, 1);
        assert_eq!(LAN_LLDP_SUMMARY_WIRE_LEN, 128);
        assert_eq!(LAN_LLDP_SUMMARY_ID_MAX_LEN, 32);
        assert_eq!(LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED, 1 << 0);
        assert_eq!(LAN_LLDP_SUMMARY_FLAG_HAS_LATEST, 1 << 1);
        assert_eq!(LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4, 1 << 2);
        assert_eq!(UDP_DIAG_LLDP_REPLY_FRAME_LEN, 170);

        let mut chassis_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        chassis_id[..6].copy_from_slice(&PEER_MAC.octets());
        let mut port_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        port_id[..7].copy_from_slice(b"ge-0/14");

        let summary = LanLldpSummarySnapshot {
            table_enabled: true,
            has_latest: true,
            active_neighbors: 3,
            table_capacity: 8,
            latest_ttl_secs: 120,
            now_ms: 0x0102_0304,
            frames_accepted: 0x0506_0708,
            frames_rejected: 0x090A_0B0C,
            neighbors_added: 0x1D1E_1F20,
            neighbors_expired: 0x0D0E_0F10,
            neighbors_evicted: 0x1112_1314,
            latest_remaining_ttl_ms: 0x1516_1718,
            latest_last_seen_ms: 0x191A_1B1C,
            latest_src_mac: PEER_MAC,
            latest_mgmt_ipv4: Some(PEER_IP),
            latest_chassis_subtype: LLDP_CHASSIS_SUBTYPE_MAC,
            latest_chassis_id: chassis_id,
            latest_chassis_len: 6,
            latest_port_subtype: LLDP_PORT_SUBTYPE_IF_NAME,
            latest_port_id: port_id,
            latest_port_len: 7,
        };
        assert_eq!(summary.latest_chassis_id_bytes(), &PEER_MAC.octets());
        assert_eq!(summary.latest_port_id_bytes(), b"ge-0/14");

        let mut buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];
        // Buffer too small rejected.
        assert_eq!(
            encode_lan_lldp_summary(&summary, &mut buf[..LAN_LLDP_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Exact 128-byte wire layout verification + round-trip.
        let n = encode_lan_lldp_summary(&summary, &mut buf).unwrap();
        assert_eq!(n, LAN_LLDP_SUMMARY_WIRE_LEN);
        assert_eq!(&buf[0..4], b"NLL1");
        assert_eq!(buf[4], 1);
        assert_eq!(
            buf[5],
            LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED
                | LAN_LLDP_SUMMARY_FLAG_HAS_LATEST
                | LAN_LLDP_SUMMARY_FLAG_HAS_MGMT_IPV4
        );
        assert_eq!(&buf[6..8], &3u16.to_le_bytes());
        assert_eq!(&buf[8..10], &8u16.to_le_bytes());
        assert_eq!(&buf[10..12], &120u16.to_le_bytes());
        assert_eq!(&buf[12..16], &0x0102_0304u32.to_le_bytes());
        assert_eq!(&buf[16..20], &0x0506_0708u32.to_le_bytes());
        assert_eq!(&buf[20..24], &0x090A_0B0Cu32.to_le_bytes());
        assert_eq!(&buf[24..28], &0x0D0E_0F10u32.to_le_bytes());
        assert_eq!(&buf[28..32], &0x1112_1314u32.to_le_bytes());
        assert_eq!(&buf[32..36], &0x1516_1718u32.to_le_bytes());
        assert_eq!(&buf[36..42], &PEER_MAC.octets());
        assert_eq!(buf[42], LLDP_CHASSIS_SUBTYPE_MAC);
        assert_eq!(buf[43], 6);
        assert_eq!(buf[44], LLDP_PORT_SUBTYPE_IF_NAME);
        assert_eq!(buf[45], 7);
        assert_eq!(&buf[46..48], &[0, 0]);
        assert_eq!(&buf[48..52], &PEER_IP.octets());
        assert_eq!(&buf[52..58], &PEER_MAC.octets());
        assert_eq!(&buf[58..84], &[0u8; 26]);
        assert_eq!(&buf[84..91], b"ge-0/14");
        assert_eq!(&buf[91..116], &[0u8; 25]);
        assert_eq!(&buf[116..120], &0x191A_1B1Cu32.to_le_bytes());
        assert_eq!(&buf[120..124], &0x1D1E_1F20u32.to_le_bytes());
        assert_eq!(&buf[124..128], &crc32c(&buf[..124]).to_le_bytes());

        assert_eq!(decode_lan_lldp_summary(&buf), Ok(summary));

        // Round-trip without latest neighbor & without mgmt IPv4.
        let no_latest = LanLldpSummarySnapshot {
            table_enabled: true,
            has_latest: false,
            table_capacity: 8,
            now_ms: 4_200,
            ..LanLldpSummarySnapshot::zero()
        };
        let mut no_latest_buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_lldp_summary(&no_latest, &mut no_latest_buf),
            Ok(LAN_LLDP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(no_latest_buf[5], LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED);
        assert_eq!(&no_latest_buf[48..52], &[0u8; 4]);
        assert_eq!(decode_lan_lldp_summary(&no_latest_buf), Ok(no_latest));

        // Round-trip with latest neighbor and mgmt_ipv4 == None.
        let no_mgmt = LanLldpSummarySnapshot {
            latest_mgmt_ipv4: None,
            ..summary
        };
        let mut no_mgmt_buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_lldp_summary(&no_mgmt, &mut no_mgmt_buf),
            Ok(LAN_LLDP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(
            no_mgmt_buf[5],
            LAN_LLDP_SUMMARY_FLAG_TABLE_ENABLED | LAN_LLDP_SUMMARY_FLAG_HAS_LATEST
        );
        assert_eq!(&no_mgmt_buf[48..52], &[0u8; 4]);
        assert_eq!(decode_lan_lldp_summary(&no_mgmt_buf), Ok(no_mgmt));

        // Zeroed snapshot round-trip.
        let mut zero_buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_lldp_summary(&ZERO_SNAP, &mut zero_buf),
            Ok(LAN_LLDP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_lldp_summary(&zero_buf), Ok(ZERO_SNAP));

        // Truncation of >32-byte port_id and chassis_id + zero-padding beyond clamped len.
        let mut long_snap = summary;
        long_snap.latest_chassis_id = [0xAA; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        long_snap.latest_chassis_len = 50; // clamped to 32
        long_snap.latest_port_id = [0xBB; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        long_snap.latest_port_len = 4; // trailing bytes [4..32] must be zero-padded on wire
        assert_eq!(long_snap.latest_chassis_id_bytes().len(), 32);
        assert_eq!(long_snap.latest_port_id_bytes(), &[0xBB; 4]);
        let mut trunc_buf = [0xFFu8; LAN_LLDP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_lldp_summary(&long_snap, &mut trunc_buf),
            Ok(LAN_LLDP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(trunc_buf[43], 32);
        assert_eq!(trunc_buf[45], 4);
        assert_eq!(&trunc_buf[88..116], &[0u8; 28]);
        let decoded_trunc = decode_lan_lldp_summary(&trunc_buf).unwrap();
        assert_eq!(decoded_trunc.latest_chassis_len, 32);
        assert_eq!(decoded_trunc.latest_chassis_id_bytes(), &[0xAA; 32]);
        assert_eq!(decoded_trunc.latest_port_len, 4);
        assert_eq!(decoded_trunc.latest_port_id_bytes(), &[0xBB; 4]);
        assert_eq!(&decoded_trunc.latest_port_id[4..32], &[0u8; 28]);

        // from_table truncation, wrap-safe recency selection, tie-breaking, and evicted sum.
        let mut table: LldpNeighborTable<2> = LldpNeighborTable::new();
        let mut lldp_frame = [0u8; 256];
        let long_port = "ethernet-very-long-interface-name-0123456789";
        let f1 = build_lldp_frame(
            PEER_MAC,
            Some(long_port),
            60,
            None,
            None,
            Some(PEER_IP),
            1,
            &mut lldp_frame,
        )
        .unwrap();
        table.handle_ethernet_frame(&lldp_frame[..f1], Some(LOCAL_MAC), u32::MAX - 500);
        // Second neighbor heard at the exact same timestamp -> tie broken by slot iteration order (PEER_MAC wins).
        let f2 = build_lldp_frame(
            OTHER_MAC,
            Some("eth1"),
            60,
            None,
            None,
            None,
            1,
            &mut lldp_frame,
        )
        .unwrap();
        table.handle_ethernet_frame(&lldp_frame[..f2], Some(LOCAL_MAC), u32::MAX - 500);
        let tie_snap = LanLldpSummarySnapshot::from_table(&table, 500);
        assert_eq!(tie_snap.active_neighbors, 2);
        assert_eq!(tie_snap.table_capacity, 2);
        assert_eq!(tie_snap.latest_src_mac, PEER_MAC);
        assert_eq!(tie_snap.latest_port_len, 32);
        assert_eq!(tie_snap.latest_port_id_bytes(), &long_port.as_bytes()[..32]);

        // Refresh OTHER_MAC later (across u32 wrap) -> OTHER_MAC is now strictly more recent.
        table.handle_ethernet_frame(&lldp_frame[..f2], Some(LOCAL_MAC), 200);
        let wrap_snap = LanLldpSummarySnapshot::from_table(&table, 500);
        assert_eq!(wrap_snap.latest_src_mac, OTHER_MAC);
        assert_eq!(wrap_snap.latest_last_seen_ms, 200);
        assert_eq!(wrap_snap.latest_remaining_ttl_ms, 59_700);
        assert_eq!(wrap_snap.latest_mgmt_ipv4, None);

        // 1. Bad lengths (short and long).
        assert_eq!(
            decode_lan_lldp_summary(&buf[..LAN_LLDP_SUMMARY_WIRE_LEN - 1]),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut long_buf = [0u8; LAN_LLDP_SUMMARY_WIRE_LEN + 1];
        long_buf[..LAN_LLDP_SUMMARY_WIRE_LEN].copy_from_slice(&buf);
        assert_eq!(
            decode_lan_lldp_summary(&long_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // 2. Bad magic (even with recomputed CRC).
        let mut bad_magic = buf;
        bad_magic[3] = b'2';
        let crc = crc32c(&bad_magic[..124]).to_le_bytes();
        bad_magic[124..128].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_lldp_summary(&bad_magic),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. Bad version (even with recomputed CRC).
        let mut bad_ver = buf;
        bad_ver[4] = 2;
        let crc = crc32c(&bad_ver[..124]).to_le_bytes();
        bad_ver[124..128].copy_from_slice(&crc);
        assert_eq!(
            decode_lan_lldp_summary(&bad_ver),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. Reserved flag bits set (even with recomputed CRC).
        for bad_flag in [0x08u8, 0x10u8, 0x80u8, 0xFFu8] {
            let mut bad_flags = buf;
            bad_flags[5] |= bad_flag;
            let crc = crc32c(&bad_flags[..124]).to_le_bytes();
            bad_flags[124..128].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_lldp_summary(&bad_flags),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 5. Non-zero reserved bytes [46] or [47] (even with recomputed CRC).
        for idx in [46usize, 47usize] {
            let mut bad_res = buf;
            bad_res[idx] = 0x01;
            let crc = crc32c(&bad_res[..124]).to_le_bytes();
            bad_res[124..128].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_lldp_summary(&bad_res),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 6. Bad latest_chassis_len / latest_port_len > 32 (even with recomputed CRC).
        for (idx, bad_len) in [
            (43usize, 33u8),
            (43usize, 255u8),
            (45usize, 33u8),
            (45usize, 64u8),
        ] {
            let mut bad_id_len = buf;
            bad_id_len[idx] = bad_len;
            let crc = crc32c(&bad_id_len[..124]).to_le_bytes();
            bad_id_len[124..128].copy_from_slice(&crc);
            assert_eq!(
                decode_lan_lldp_summary(&bad_id_len),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // 7. CRC-32C mismatch (bit flip in body and in trailing CRC).
        let mut bad_body_crc = buf;
        bad_body_crc[60] ^= 0x01;
        assert_eq!(
            decode_lan_lldp_summary(&bad_body_crc),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut bad_tail_crc = buf;
        bad_tail_crc[127] ^= 0x80;
        assert_eq!(
            decode_lan_lldp_summary(&bad_tail_crc),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn lldp_unicast_broadcast_none_and_buffer_too_small() {
        use crate::lldp::{LLDP_CHASSIS_SUBTYPE_MAC, LLDP_PORT_SUBTYPE_IF_NAME};

        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();

        let mut chassis_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        chassis_id[..6].copy_from_slice(&PEER_MAC.octets());
        let mut port_id = [0u8; LAN_LLDP_SUMMARY_ID_MAX_LEN];
        port_id[..4].copy_from_slice(b"eth0");

        let explicit_lldp = LanLldpSummarySnapshot {
            table_enabled: true,
            has_latest: true,
            active_neighbors: 2,
            table_capacity: 8,
            latest_ttl_secs: 120,
            now_ms: 44_444,
            frames_accepted: 9,
            frames_rejected: 2,
            neighbors_added: 4,
            neighbors_expired: 1,
            neighbors_evicted: 1,
            latest_remaining_ttl_ms: 115_000,
            latest_last_seen_ms: 39_444,
            latest_src_mac: PEER_MAC,
            latest_mgmt_ipv4: Some(PEER_IP),
            latest_chassis_subtype: LLDP_CHASSIS_SUBTYPE_MAC,
            latest_chassis_id: chassis_id,
            latest_chassis_len: 6,
            latest_port_subtype: LLDP_PORT_SUBTYPE_IF_NAME,
            latest_port_id: port_id,
            latest_port_len: 4,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast LLDP with Some(&explicit_lldp) -> LldpReply(170).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            47_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_LLDP,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ev = resp
            .handle_ethernet_frame_full(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                44_444,
                &snap,
                None,
                None,
                Some(&explicit_lldp),
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_LLDP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 47_001);
        assert_eq!(parsed.payload.len(), LAN_LLDP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_LLDP_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_lldp_summary(parsed.payload).unwrap(),
            explicit_lldp
        );

        // 2. Broadcast LLDP with lldp = None -> LldpReply(170), table_enabled == false, now_ms set.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            47_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_LLDP,
            &mut req,
        );
        let ev = resp
            .handle_ethernet_frame_full(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &snap,
                None,
                None,
                None,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN));
        let parsed_bcast = parse_eth_ipv4_udp(&out[..UDP_DIAG_LLDP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_bcast.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_bcast.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_bcast.ipv4.identification, 1);
        assert_eq!(parsed_bcast.udp.dst_port, 47_002);
        assert_eq!(
            decode_lan_lldp_summary(parsed_bcast.payload).unwrap(),
            LanLldpSummarySnapshot {
                now_ms: 55_555,
                ..LanLldpSummarySnapshot::zero()
            }
        );

        // 3. Backwards-compatible handle_ethernet_frame delegates LLDP with lldp = None.
        let ev_compat = resp
            .handle_ethernet_frame(&req[..unicast_len], LOCAL_MAC, LOCAL_IP, &snap, &mut out)
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN)
        );
        let parsed_compat = parse_eth_ipv4_udp(&out[..UDP_DIAG_LLDP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_compat.ipv4.identification, 2);
        assert_eq!(
            decode_lan_lldp_summary(parsed_compat.payload).unwrap(),
            LanLldpSummarySnapshot {
                now_ms: snap.captured_ms as u32,
                ..LanLldpSummarySnapshot::zero()
            }
        );

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing lldp_replies_sent or ip_id.
        let mut small = [0u8; UDP_DIAG_LLDP_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_full(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                66_666,
                &snap,
                None,
                None,
                Some(&explicit_lldp),
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().lldp_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. Mix all 5 commands to verify total_replies_sent() and contiguous ip_id.
        for (port_off, cmd, expected_ev) in [
            (
                3u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                4u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                5u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                6u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                47_000 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_full(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    66_670,
                    &snap,
                    None,
                    None,
                    Some(&explicit_lldp),
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        // ip_id after 3 LLDP + 4 other replies = 7; check last reply (STAT) had ip_id == 6.
        let parsed_stat = parse_eth_ipv4_udp(&out[..UDP_DIAG_STAT_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_stat.ipv4.identification, 6);

        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 3);
        assert_eq!(resp.stats().time_replies_sent, 0);
        assert_eq!(resp.stats().total_replies_sent(), 7);
    }

    #[test]
    fn ptp_sync_state_and_nlt1_roundtrip_and_from_sources() {
        use crate::ptp::{
            PTP_FLAG_TWO_STEP, PTP_L2_EVENT_FRAME_LEN, PTP_L2_MULTICAST_MAC, PtpHeader, PtpMessage,
            PtpMessageType, PtpPortIdentity, PtpTimestamp, build_ptp_l2_frame,
        };
        use crate::sntp::NtpTimestamp;

        const ZERO_SNAP: LanTimeSyncSummarySnapshot = LanTimeSyncSummarySnapshot::zero();
        assert_eq!(ZERO_SNAP, LanTimeSyncSummarySnapshot::default());
        assert_eq!(ZERO_SNAP.flags(), 0);
        assert_eq!(LAN_TIME_SYNC_SUMMARY_WIRE_LEN, 88);
        assert_eq!(UDP_DIAG_TIME_REPLY_FRAME_LEN, 130);

        for (raw, expected) in [
            (0u8, Some(PtpSyncState::Disabled)),
            (1u8, Some(PtpSyncState::Listening)),
            (2u8, Some(PtpSyncState::Locked)),
            (3u8, Some(PtpSyncState::Holdover)),
            (4u8, None),
            (255u8, None),
        ] {
            assert_eq!(PtpSyncState::from_u8(raw), expected);
            if let Some(st) = expected {
                assert_eq!(st.to_u8(), raw);
            }
        }
        assert_eq!(PtpSyncState::default(), PtpSyncState::Disabled);

        let mut buf = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN];

        // 1. Disabled PTP + no SNTP.
        let disabled = LanTimeSyncSummarySnapshot::from_sources(None, 4, None, None, 0, 100);
        assert_eq!(disabled.now_ms, 100);
        assert!(!disabled.ptp_enabled);
        assert!(!disabled.ptp_locked);
        assert!(!disabled.ptp_has_sample);
        assert_eq!(disabled.ptp_state, PtpSyncState::Disabled);
        assert_eq!(disabled.ptp_steps_removed, 0);
        assert!(!disabled.sntp_server_enabled);
        assert!(!disabled.sntp_synced);
        assert_eq!(disabled.sntp_stratum, 0);
        assert_eq!(encode_lan_time_sync_summary(&disabled, &mut buf), Ok(88));
        assert_eq!(decode_lan_time_sync_summary(&buf), Ok(disabled));

        // 2. Listening PTP (UDPv4, domain 12) + SNTP server stratum 3 (unsynced).
        let mut ptp = PtpV2Client::new(LOCAL_MAC)
            .with_transport(PtpTransport::UdpIpv4)
            .with_domain(12)
            .with_sync_timeout_ms(5_000);
        let listening =
            LanTimeSyncSummarySnapshot::from_sources(Some(&ptp), 3, Some(3), None, 7, 500);
        assert!(listening.ptp_enabled);
        assert!(!listening.ptp_locked);
        assert!(!listening.ptp_has_sample);
        assert_eq!(listening.ptp_transport, PtpTransport::UdpIpv4);
        assert_eq!(listening.ptp_state, PtpSyncState::Listening);
        assert_eq!(listening.ptp_domain, 12);
        assert_eq!(listening.ptp_steps_removed, 0);
        assert!(listening.sntp_server_enabled);
        assert!(!listening.sntp_synced);
        assert_eq!(listening.sntp_stratum, 3);
        assert_eq!(listening.sntp_replies_sent, 7);
        assert_eq!(listening.sntp_server_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            listening.flags(),
            LAN_TIME_SYNC_FLAG_PTP_ENABLED
                | LAN_TIME_SYNC_FLAG_PTP_TRANSPORT_UDP
                | LAN_TIME_SYNC_FLAG_SNTP_SERVER_ENABLED
        );
        assert_eq!(encode_lan_time_sync_summary(&listening, &mut buf), Ok(88));
        assert_eq!(decode_lan_time_sync_summary(&buf), Ok(listening));

        // 3. Locked PTP (after two-step Sync + Follow_Up + Delay_Resp with negative offset) +
        //    SNTP client synced with negative offset and saturated rtt_us.
        let master_port = PtpPortIdentity::from_mac(PEER_MAC, 2);
        let slave_port = PtpPortIdentity::from_mac(LOCAL_MAC, 1);
        let mut sync_frame = [0u8; 128];
        let mut fup_frame = [0u8; 128];
        let mut dresp_frame = [0u8; 128];
        let mut sync_hdr = PtpHeader::new(PtpMessageType::Sync, 12, master_port, 1);
        sync_hdr.flags = PTP_FLAG_TWO_STEP;
        let sync_msg = PtpMessage::Sync {
            header: sync_hdr,
            origin_timestamp: PtpTimestamp::ZERO,
        };
        let sync_len =
            build_ptp_l2_frame(PEER_MAC, PTP_L2_MULTICAST_MAC, &sync_msg, &mut sync_frame).unwrap();
        let fup_msg = PtpMessage::FollowUp {
            header: PtpHeader::new(PtpMessageType::FollowUp, 12, master_port, 1),
            precise_origin_timestamp: PtpTimestamp::from_total_ns(2_000_000_000),
        };
        let fup_len =
            build_ptp_l2_frame(PEER_MAC, PTP_L2_MULTICAST_MAC, &fup_msg, &mut fup_frame).unwrap();
        ptp.handle_ethernet_frame(&sync_frame[..sync_len], 1_000, 1_999_900_000)
            .unwrap();
        ptp.handle_ethernet_frame(&fup_frame[..fup_len], 1_000, 1_999_905_000)
            .unwrap();
        let mut l2_ptp = PtpV2Client::new(LOCAL_MAC)
            .with_domain(12)
            .with_sync_timeout_ms(5_000);
        l2_ptp
            .handle_ethernet_frame(&sync_frame[..sync_len], 1_000, 1_999_900_000)
            .unwrap();
        l2_ptp
            .handle_ethernet_frame(&fup_frame[..fup_len], 1_000, 1_999_905_000)
            .unwrap();
        let mut dreq_buf = [0u8; 128];
        assert_eq!(
            l2_ptp.poll_tx(1_000, 2_001_000_000, &mut dreq_buf),
            Ok(Some(PTP_L2_EVENT_FRAME_LEN))
        );
        let dresp_msg = PtpMessage::DelayResp {
            header: PtpHeader::new(PtpMessageType::DelayResp, 12, master_port, 0),
            receive_timestamp: PtpTimestamp::from_total_ns(2_001_140_000),
            requesting_port_identity: slave_port,
        };
        let dresp_len =
            build_ptp_l2_frame(PEER_MAC, PTP_L2_MULTICAST_MAC, &dresp_msg, &mut dresp_frame)
                .unwrap();
        l2_ptp
            .handle_ethernet_frame(&dresp_frame[..dresp_len], 1_010, 2_001_150_000)
            .unwrap();

        let sntp_sample = SntpClockSample {
            server_ip: PEER_IP,
            stratum: 1,
            reference_id: *b"GPS\0",
            offset_us: -42_500,
            rtt_us: u64::from(u32::MAX) + 77,
            server_tx_ts: NtpTimestamp::ZERO,
        };

        let locked = LanTimeSyncSummarySnapshot::from_sources(
            Some(&l2_ptp),
            2,
            Some(2),
            Some((&sntp_sample, 1_200)),
            11,
            1_500,
        );
        assert!(locked.ptp_enabled);
        assert!(locked.ptp_locked);
        assert!(locked.ptp_has_sample);
        assert_eq!(locked.ptp_transport, PtpTransport::Layer2);
        assert_eq!(locked.ptp_state, PtpSyncState::Locked);
        assert_eq!(locked.ptp_domain, 12);
        assert_eq!(locked.ptp_steps_removed, 2);
        assert_eq!(locked.ptp_gm_clock_id, master_port.clock_id);
        assert_eq!(locked.ptp_gm_port_number, 2);
        assert!(locked.ptp_offset_ns < 0);
        assert_eq!(locked.ptp_clock_updates, 2);
        assert_eq!(locked.ptp_last_update_ms, 1_010);
        assert!(locked.sntp_server_enabled);
        assert!(locked.sntp_synced);
        assert_eq!(locked.sntp_stratum, 1);
        assert_eq!(locked.sntp_last_sync_ms, 1_200);
        assert_eq!(locked.sntp_offset_us, -42_500);
        assert_eq!(locked.sntp_rtt_us, u32::MAX);
        assert_eq!(locked.sntp_replies_sent, 11);
        assert_eq!(locked.sntp_server_ip, PEER_IP);

        assert_eq!(encode_lan_time_sync_summary(&locked, &mut buf), Ok(88));
        assert_eq!(&buf[0..4], &LAN_TIME_SYNC_SUMMARY_MAGIC);
        assert_eq!(buf[4], LAN_TIME_SYNC_SUMMARY_VERSION);
        assert_eq!(buf[5], locked.flags());
        assert_eq!(buf[6], PtpSyncState::Locked.to_u8());
        assert_eq!(buf[7], 12);
        assert_eq!(&buf[8..12], &1_500u32.to_le_bytes());
        assert_eq!(&buf[12..14], &2u16.to_le_bytes());
        assert_eq!(&buf[14..16], &2u16.to_le_bytes());
        assert_eq!(&buf[16..24], &master_port.clock_id);
        assert_eq!(&buf[24..32], &locked.ptp_offset_ns.to_le_bytes());
        assert_eq!(&buf[32..40], &locked.ptp_mean_path_delay_ns.to_le_bytes());
        assert_eq!(&buf[40..48], &locked.ptp_smoothed_offset_ns.to_le_bytes());
        assert_eq!(&buf[48..52], &2u32.to_le_bytes());
        assert_eq!(&buf[52..56], &1_010u32.to_le_bytes());
        assert_eq!(buf[56], 1);
        assert_eq!(&buf[57..60], &[0, 0, 0]);
        assert_eq!(&buf[60..64], &1_200u32.to_le_bytes());
        assert_eq!(&buf[64..72], &(-42_500i64).to_le_bytes());
        assert_eq!(&buf[72..76], &u32::MAX.to_le_bytes());
        assert_eq!(&buf[76..80], &11u32.to_le_bytes());
        assert_eq!(&buf[80..84], &PEER_IP.octets());
        assert_eq!(&buf[84..88], &crc32c(&buf[..84]).to_le_bytes());
        assert_eq!(decode_lan_time_sync_summary(&buf), Ok(locked));

        // 4. Holdover PTP (past sync_timeout_ms = 5_000) + SNTP server only.
        let holdover =
            LanTimeSyncSummarySnapshot::from_sources(Some(&ptp), 1, Some(4), None, 12, 8_000);
        assert!(holdover.ptp_enabled);
        assert!(!holdover.ptp_locked);
        assert!(holdover.ptp_has_sample);
        assert_eq!(holdover.ptp_transport, PtpTransport::UdpIpv4);
        assert_eq!(holdover.ptp_state, PtpSyncState::Holdover);
        assert_eq!(holdover.sntp_stratum, 4);
        assert!(!holdover.sntp_synced);
        assert_eq!(encode_lan_time_sync_summary(&holdover, &mut buf), Ok(88));
        assert_eq!(decode_lan_time_sync_summary(&buf), Ok(holdover));
    }

    #[test]
    fn nlt1_encode_and_decode_fail_closed() {
        let valid = LanTimeSyncSummarySnapshot {
            now_ms: 9_000,
            ptp_enabled: true,
            ptp_locked: true,
            ptp_has_sample: true,
            ptp_transport: PtpTransport::UdpIpv4,
            ptp_state: PtpSyncState::Locked,
            ptp_domain: 3,
            ptp_steps_removed: 1,
            ptp_gm_clock_id: [1, 2, 3, 4, 5, 6, 7, 8],
            ptp_gm_port_number: 1,
            ptp_offset_ns: -1_234,
            ptp_mean_path_delay_ns: 45_678,
            ptp_smoothed_offset_ns: -1_000,
            ptp_clock_updates: 5,
            ptp_last_update_ms: 8_900,
            sntp_server_enabled: true,
            sntp_synced: true,
            sntp_stratum: 2,
            sntp_last_sync_ms: 8_500,
            sntp_offset_us: -999,
            sntp_rtt_us: 321,
            sntp_replies_sent: 4,
            sntp_server_ip: PEER_IP,
        };

        let mut buf = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_time_sync_summary(&valid, &mut buf[..LAN_TIME_SYNC_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            encode_lan_time_sync_summary(&valid, &mut buf),
            Ok(LAN_TIME_SYNC_SUMMARY_WIRE_LEN)
        );

        // Incoherent inputs rejected on encode so invalid frames are never emitted.
        let mut scratch = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN];
        let incoherent_cases = [
            // sntp_stratum > 15
            LanTimeSyncSummarySnapshot {
                sntp_stratum: 16,
                ..valid
            },
            // sntp_synced && sntp_stratum == 0
            LanTimeSyncSummarySnapshot {
                sntp_synced: true,
                sntp_stratum: 0,
                ..valid
            },
            // !ptp_enabled with ptp_locked
            LanTimeSyncSummarySnapshot {
                ptp_enabled: false,
                ptp_locked: true,
                ptp_has_sample: false,
                ptp_state: PtpSyncState::Disabled,
                ..valid
            },
            // !ptp_enabled with ptp_has_sample
            LanTimeSyncSummarySnapshot {
                ptp_enabled: false,
                ptp_locked: false,
                ptp_has_sample: true,
                ptp_state: PtpSyncState::Disabled,
                ..valid
            },
            // !ptp_enabled with non-Disabled state
            LanTimeSyncSummarySnapshot {
                ptp_enabled: false,
                ptp_locked: false,
                ptp_has_sample: false,
                ptp_state: PtpSyncState::Listening,
                ..valid
            },
            // ptp_enabled with Disabled state
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: false,
                ptp_has_sample: false,
                ptp_state: PtpSyncState::Disabled,
                ..valid
            },
            // ptp_locked with Holdover state
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: true,
                ptp_has_sample: true,
                ptp_state: PtpSyncState::Holdover,
                ..valid
            },
            // ptp_locked without sample
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: true,
                ptp_has_sample: false,
                ptp_state: PtpSyncState::Locked,
                ..valid
            },
            // !ptp_locked with Locked state
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: false,
                ptp_has_sample: true,
                ptp_state: PtpSyncState::Locked,
                ..valid
            },
            // Holdover without sample
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: false,
                ptp_has_sample: false,
                ptp_state: PtpSyncState::Holdover,
                ..valid
            },
            // Listening with sample
            LanTimeSyncSummarySnapshot {
                ptp_enabled: true,
                ptp_locked: false,
                ptp_has_sample: true,
                ptp_state: PtpSyncState::Listening,
                ..valid
            },
        ];
        for bad in incoherent_cases {
            assert_eq!(
                encode_lan_time_sync_summary(&bad, &mut scratch),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Decode length checks: < 88 -> BUFFER_TOO_SMALL, > 88 -> INVALID_ARGUMENT.
        assert_eq!(
            decode_lan_time_sync_summary(&buf[..0]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            decode_lan_time_sync_summary(&buf[..LAN_TIME_SYNC_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut long_buf = [0u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN + 1];
        long_buf[..LAN_TIME_SYNC_SUMMARY_WIRE_LEN].copy_from_slice(&buf);
        assert_eq!(
            decode_lan_time_sync_summary(&long_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        let resign = |mut frame: [u8; LAN_TIME_SYNC_SUMMARY_WIRE_LEN]| {
            let crc = crc32c(&frame[..84]).to_le_bytes();
            frame[84..88].copy_from_slice(&crc);
            frame
        };

        // Bad magic.
        let mut bad_magic = buf;
        bad_magic[3] = b'2';
        assert_eq!(
            decode_lan_time_sync_summary(&resign(bad_magic)),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version.
        let mut bad_ver = buf;
        bad_ver[4] = 2;
        assert_eq!(
            decode_lan_time_sync_summary(&resign(bad_ver)),
            Err(Status::INVALID_ARGUMENT)
        );

        // Reserved flag bits 6..=7.
        for bit in [1u8 << 6, 1u8 << 7, 0xC0] {
            let mut bad_flags = buf;
            bad_flags[5] |= bit;
            assert_eq!(
                decode_lan_time_sync_summary(&resign(bad_flags)),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Invalid ptp_state byte.
        for raw_state in [4u8, 255u8] {
            let mut bad_state = buf;
            bad_state[6] = raw_state;
            assert_eq!(
                decode_lan_time_sync_summary(&resign(bad_state)),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Incoherent state vs flags on decode (e.g. Locked state with PTP_LOCKED bit cleared).
        let mut bad_incoherent = buf;
        bad_incoherent[5] &= !LAN_TIME_SYNC_FLAG_PTP_LOCKED;
        assert_eq!(
            decode_lan_time_sync_summary(&resign(bad_incoherent)),
            Err(Status::INVALID_ARGUMENT)
        );

        // Invalid SNTP stratum (> 15 or synced with stratum 0).
        let mut bad_stratum = buf;
        bad_stratum[56] = 16;
        assert_eq!(
            decode_lan_time_sync_summary(&resign(bad_stratum)),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut zero_synced_stratum = buf;
        zero_synced_stratum[56] = 0;
        assert_eq!(
            decode_lan_time_sync_summary(&resign(zero_synced_stratum)),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero reserved bytes [57..60].
        for idx in 57usize..60usize {
            let mut bad_res = buf;
            bad_res[idx] = 0x01;
            assert_eq!(
                decode_lan_time_sync_summary(&resign(bad_res)),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // CRC-32C mismatch (body and trailer).
        let mut bad_body_crc = buf;
        bad_body_crc[24] ^= 0x01;
        assert_eq!(
            decode_lan_time_sync_summary(&bad_body_crc),
            Err(Status::INVALID_ARGUMENT)
        );
        let mut bad_tail_crc = buf;
        bad_tail_crc[87] ^= 0x80;
        assert_eq!(
            decode_lan_time_sync_summary(&bad_tail_crc),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn time_unicast_broadcast_fallback_context_and_buffer_too_small() {
        let mut resp = UdpDiagResponder::with_default_port();
        let mut snap = sample_health();
        snap.active_subsystems |= LAN_SUBSYSTEM_PTP | LAN_SUBSYSTEM_SNTP;
        snap.ptp_locked = true;
        snap.ptp_offset_ns = Some(-25_000);
        snap.ptp_mean_path_delay_ns = Some(80_000);
        snap.ptp_smoothed_offset_ns = Some(-24_000);
        snap.ptp_clock_updates = 6;
        snap.sntp_replies_sent = 3;

        let explicit_time = LanTimeSyncSummarySnapshot {
            now_ms: 77_777,
            ptp_enabled: true,
            ptp_locked: true,
            ptp_has_sample: true,
            ptp_transport: PtpTransport::UdpIpv4,
            ptp_state: PtpSyncState::Locked,
            ptp_domain: 4,
            ptp_steps_removed: 2,
            ptp_gm_clock_id: [0x02, 0xAA, 0xBB, 0xFF, 0xFE, 0xCC, 0xDD, 0xEE],
            ptp_gm_port_number: 1,
            ptp_offset_ns: -12_345,
            ptp_mean_path_delay_ns: 67_890,
            ptp_smoothed_offset_ns: -12_000,
            ptp_clock_updates: 19,
            ptp_last_update_ms: 77_500,
            sntp_server_enabled: true,
            sntp_synced: true,
            sntp_stratum: 2,
            sntp_last_sync_ms: 77_000,
            sntp_offset_us: -500,
            sntp_rtt_us: 1_200,
            sntp_replies_sent: 8,
            sntp_server_ip: PEER_IP,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast TIME with explicit UdpDiagContext -> TimeReply(130).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_TIME,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_time_sync(&explicit_time);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_777,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_001);
        assert_eq!(parsed.payload.len(), LAN_TIME_SYNC_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_TIME_SYNC_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_time_sync_summary(parsed.payload).unwrap(),
            explicit_time
        );

        // 2. Broadcast TIME with time_sync = None -> fallback from health.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_002,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_TIME,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                88_888,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_time_sync_summary(parsed_fb.payload).unwrap();
        assert_eq!(decoded_fb.now_ms, 88_888);
        assert!(decoded_fb.ptp_enabled);
        assert!(decoded_fb.ptp_locked);
        assert!(decoded_fb.ptp_has_sample);
        assert_eq!(decoded_fb.ptp_state, PtpSyncState::Locked);
        assert_eq!(decoded_fb.ptp_offset_ns, -25_000);
        assert_eq!(decoded_fb.ptp_mean_path_delay_ns, 80_000);
        assert_eq!(decoded_fb.ptp_smoothed_offset_ns, -24_000);
        assert_eq!(decoded_fb.ptp_clock_updates, 6);
        assert!(decoded_fb.sntp_server_enabled);
        assert!(!decoded_fb.sntp_synced);
        assert_eq!(decoded_fb.sntp_replies_sent, 3);

        // 3. Fallback via backwards-compatible handle_ethernet_frame (holdover & listening).
        let mut holdover_snap = snap;
        holdover_snap.ptp_locked = false;
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &holdover_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN)
        );
        let parsed_ho = parse_eth_ipv4_udp(&out[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        let decoded_ho = decode_lan_time_sync_summary(parsed_ho.payload).unwrap();
        assert_eq!(decoded_ho.now_ms, holdover_snap.captured_ms as u32);
        assert_eq!(decoded_ho.ptp_state, PtpSyncState::Holdover);
        assert!(!decoded_ho.ptp_locked);
        assert!(decoded_ho.ptp_has_sample);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing time_replies_sent.
        let mut small = [0u8; UDP_DIAG_TIME_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                99_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().time_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 6 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&explicit_time);
        for (port_off, cmd, expected_ev) in [
            (
                10u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                11u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                12u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                13u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                14u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                15u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_000 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    99_100,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_TIME_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 8);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 9);
    }

    #[test]
    fn mdns_summary_nlm1_roundtrip_and_utf8_truncation() {
        use crate::mdns::{MdnsServiceConfig, build_mdns_announcement};

        assert_eq!(LAN_MDNS_SUMMARY_WIRE_LEN, 128);
        assert_eq!(UDP_DIAG_MDNS_REPLY_FRAME_LEN, 170);

        // 1. Empty cache summary round-trips cleanly.
        let mut cache = MdnsPeerCache::<4>::new("_http._tcp");
        let empty_snap = LanMdnsSummarySnapshot::from_cache(&cache, 1_000);
        assert!(empty_snap.discovery_enabled);
        assert!(!empty_snap.has_latest);
        assert_eq!(empty_snap.now_ms, 1_000);
        assert_eq!(empty_snap.active_peers, 0);
        assert_eq!(empty_snap.stale_peers, 0);
        assert_eq!(empty_snap.expired_peers, 0);
        assert_eq!(empty_snap.capacity, 4);
        assert_eq!(empty_snap.service_type_str(), "_http._tcp");
        assert_eq!(empty_snap.latest_hostname_str(), "");
        assert_eq!(empty_snap.flags(), LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED);

        let mut wire = [0xAAu8; LAN_MDNS_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_mdns_summary(&empty_snap, &mut wire),
            Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_MDNS_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_MDNS_SUMMARY_VERSION);
        assert_eq!(wire[5], LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED);
        assert_eq!(&wire[26..28], &[0, 0]);
        assert_eq!(&wire[120..124], &[0, 0, 0, 0]);
        assert_eq!(decode_lan_mdns_summary(&wire), Ok(empty_snap));

        // 2. Active + stale + expired peers simultaneously.
        let mut pkt = [0u8; 512];
        // Peer A: ttl 120s at t=1_000 -> stale at t=95_000 (26s left <= 30s).
        let cfg_a = MdnsServiceConfig::new("node-stale", "_http._tcp", 8080, PEER_IP).with_ttl(120);
        let len_a = build_mdns_announcement(&cfg_a, &mut pkt).unwrap();
        let _ = cache.ingest_mdns_payload(&pkt[..len_a], 1_000);

        // Peer B: ttl 20s at t=2_000 -> expired at t=95_000.
        let cfg_b = MdnsServiceConfig::new("node-old", "_http._tcp", 8081, OTHER_IP).with_ttl(20);
        let len_b = build_mdns_announcement(&cfg_b, &mut pkt).unwrap();
        let _ = cache.ingest_mdns_payload(&pkt[..len_b], 2_000);

        // Peer C: long 55-byte hostname, ttl 200s at t=5_000 -> latest active & fresh at t=95_000.
        let long_host = "node-0123456789-0123456789-0123456789-0123456789-abcdef";
        assert_eq!(long_host.len(), 55);
        let cfg_c = MdnsServiceConfig::new(
            long_host,
            "_http._tcp",
            8443,
            Ipv4Addr::new(192, 168, 50, 88),
        )
        .with_ttl(200);
        let len_c = build_mdns_announcement(&cfg_c, &mut pkt).unwrap();
        let _ = cache.ingest_mdns_payload(&pkt[..len_c], 5_000);

        let snap = LanMdnsSummarySnapshot::from_cache(&cache, 95_000);
        assert!(snap.discovery_enabled);
        assert!(snap.has_latest);
        assert_eq!(snap.now_ms, 95_000);
        assert_eq!(snap.active_peers, 2);
        assert_eq!(snap.stale_peers, 1);
        assert_eq!(snap.expired_peers, 1);
        assert_eq!(snap.capacity, 4);
        assert_eq!(snap.service_type_str(), "_http._tcp");
        assert_eq!(
            snap.latest_hostname_len,
            LAN_MDNS_SUMMARY_HOST_MAX_LEN as u8
        );
        assert_eq!(
            snap.latest_hostname_str(),
            &long_host[..LAN_MDNS_SUMMARY_HOST_MAX_LEN]
        );
        assert_eq!(snap.latest_ipv4, Ipv4Addr::new(192, 168, 50, 88));
        assert_eq!(snap.latest_port, 8443);
        assert_eq!(snap.latest_ttl_secs, 200);
        assert_eq!(snap.latest_remaining_ttl_secs, 110);
        assert_eq!(snap.latest_last_seen_ms, 5_000);
        assert_eq!(
            snap.flags(),
            LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED | LAN_MDNS_SUMMARY_FLAG_HAS_LATEST
        );

        assert_eq!(
            encode_lan_mdns_summary(&snap, &mut wire),
            Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
        );
        let expected_crc = crc32c(&wire[..124]).to_le_bytes();
        assert_eq!(&wire[124..128], &expected_crc);
        assert_eq!(decode_lan_mdns_summary(&wire), Ok(snap));

        // 3. UTF-8 multi-byte boundary truncation on both service_type (32B) and hostname (48B).
        let svc_utf8 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa€z"; // 30 + 3 + 1 = 34 bytes
        let utf8_cache = MdnsPeerCache::<2>::new(svc_utf8);
        let utf8_snap = LanMdnsSummarySnapshot::from_cache(&utf8_cache, 2_000);
        assert_eq!(utf8_snap.service_type_len, 30);
        assert_eq!(
            utf8_snap.service_type_str(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        );
        assert_eq!(utf8_snap.service_type[30..32], [0, 0]);
        assert_eq!(
            encode_lan_mdns_summary(&utf8_snap, &mut wire),
            Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_mdns_summary(&wire), Ok(utf8_snap));

        let host_utf8 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb€x"; // 46 + 3 + 1 = 50 bytes
        let mut host_buf = [0xFFu8; LAN_MDNS_SUMMARY_HOST_MAX_LEN];
        let copied = copy_utf8_prefix(host_utf8, &mut host_buf);
        assert_eq!(copied, 46);
        assert_eq!(
            core::str::from_utf8(&host_buf[..usize::from(copied)]).unwrap(),
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert_eq!(host_buf[46..48], [0, 0]);
    }

    #[test]
    fn mdns_summary_nlm1_fail_closed_validation() {
        fn resign_crc(buf: &mut [u8; LAN_MDNS_SUMMARY_WIRE_LEN]) {
            let crc = crc32c(&buf[..124]);
            buf[124..128].copy_from_slice(&crc.to_le_bytes());
        }

        let mut valid = LanMdnsSummarySnapshot::zero();
        valid.discovery_enabled = true;
        valid.now_ms = 5_000;
        valid.active_peers = 2;
        valid.stale_peers = 1;
        valid.expired_peers = 1;
        valid.capacity = 4;
        valid.has_latest = true;
        valid.service_type_len = copy_utf8_prefix("_http._tcp", &mut valid.service_type);
        valid.latest_hostname_len = copy_utf8_prefix("cam-01", &mut valid.latest_hostname);
        valid.latest_ipv4 = PEER_IP;
        valid.latest_port = 8080;
        valid.latest_ttl_secs = 120;
        valid.latest_remaining_ttl_secs = 90;
        valid.latest_last_seen_ms = 4_000;

        let mut wire = [0u8; LAN_MDNS_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_mdns_summary(&valid, &mut wire),
            Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_mdns_summary(&wire), Ok(valid));

        // Encode buffer too small.
        let mut small = [0u8; LAN_MDNS_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_mdns_summary(&valid, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Encode coherence & UTF-8 rejections.
        let mut bad = valid;
        bad.service_type_len = (LAN_MDNS_SUMMARY_SERVICE_MAX_LEN + 1) as u8;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.latest_hostname_len = (LAN_MDNS_SUMMARY_HOST_MAX_LEN + 1) as u8;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.stale_peers = 3;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.discovery_enabled = false;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.active_peers = 0;
        bad.stale_peers = 0;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.latest_remaining_ttl_secs = 121;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.service_type[0] = 0xFF;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.latest_hostname[0] = 0x80;
        assert_eq!(
            encode_lan_mdns_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // !has_latest requires all latest_* fields to be zero/unspecified.
        let base_no_latest = LanMdnsSummarySnapshot {
            discovery_enabled: true,
            now_ms: 5_000,
            ..LanMdnsSummarySnapshot::zero()
        };
        assert_eq!(
            encode_lan_mdns_summary(&base_no_latest, &mut wire),
            Ok(LAN_MDNS_SUMMARY_WIRE_LEN)
        );
        for mutate in [
            |s: &mut LanMdnsSummarySnapshot| s.latest_hostname_len = 1,
            |s: &mut LanMdnsSummarySnapshot| s.latest_ipv4 = PEER_IP,
            |s: &mut LanMdnsSummarySnapshot| s.latest_port = 80,
            |s: &mut LanMdnsSummarySnapshot| s.latest_ttl_secs = 60,
            |s: &mut LanMdnsSummarySnapshot| {
                s.latest_ttl_secs = 60;
                s.latest_remaining_ttl_secs = 10;
            },
            |s: &mut LanMdnsSummarySnapshot| s.latest_last_seen_ms = 1_000,
        ] {
            let mut m = base_no_latest;
            mutate(&mut m);
            assert_eq!(
                encode_lan_mdns_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Re-encode valid wire for decode mutation checks.
        encode_lan_mdns_summary(&valid, &mut wire).unwrap();

        // Decode length checks.
        assert_eq!(
            decode_lan_mdns_summary(&wire[..LAN_MDNS_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut oversized = [0u8; LAN_MDNS_SUMMARY_WIRE_LEN + 1];
        oversized[..LAN_MDNS_SUMMARY_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            decode_lan_mdns_summary(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad magic, bad version, unknown flags, bad lengths, non-zero padding, non-zero reserved,
        // invalid UTF-8, incoherent fields (all with valid CRC), and CRC mismatch.
        let mut bad_wire = wire;
        bad_wire[0] = b'X';
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[4] = 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] |= 1 << 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[6] = 33;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[7] = 49;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero padding in service_type[svc_len..] and latest_hostname[host_len..].
        let mut bad_wire = wire;
        bad_wire[40 + usize::from(valid.service_type_len)] = 0x01;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[72 + usize::from(valid.latest_hostname_len)] = 0x01;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero reserved bytes [26..28] and [120..124].
        for reserved_idx in [26usize, 27, 120, 121, 122, 123] {
            let mut bad_wire = wire;
            bad_wire[reserved_idx] = 0x01;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_mdns_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Invalid UTF-8 in service_type and latest_hostname.
        let mut bad_wire = wire;
        bad_wire[40] = 0xFF;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[72] = 0xC0;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Incoherent counts/flags with valid CRC.
        let mut bad_wire = wire;
        bad_wire[14..16].copy_from_slice(&3u16.to_le_bytes()); // stale_peers > active_peers
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] = LAN_MDNS_SUMMARY_FLAG_HAS_LATEST; // has_latest without discovery_enabled
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] = LAN_MDNS_SUMMARY_FLAG_DISCOVERY_ENABLED; // !has_latest with populated latest_*
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[32..36].copy_from_slice(&121u32.to_le_bytes()); // remaining_ttl > ttl
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // CRC-32C mismatch.
        let mut bad_wire = wire;
        bad_wire[127] ^= 0x01;
        assert_eq!(
            decode_lan_mdns_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn udp_diag_mdns_unicast_broadcast_fallback_and_all_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();

        let mut explicit_mdns = LanMdnsSummarySnapshot::zero();
        explicit_mdns.discovery_enabled = true;
        explicit_mdns.now_ms = 55_555;
        explicit_mdns.active_peers = 2;
        explicit_mdns.stale_peers = 1;
        explicit_mdns.expired_peers = 0;
        explicit_mdns.capacity = 8;
        explicit_mdns.has_latest = true;
        explicit_mdns.service_type_len =
            copy_utf8_prefix("_lemnos._tcp", &mut explicit_mdns.service_type);
        explicit_mdns.latest_hostname_len =
            copy_utf8_prefix("cam-west", &mut explicit_mdns.latest_hostname);
        explicit_mdns.latest_ipv4 = PEER_IP;
        explicit_mdns.latest_port = 8080;
        explicit_mdns.latest_ttl_secs = 120;
        explicit_mdns.latest_remaining_ttl_secs = 95;
        explicit_mdns.latest_last_seen_ms = 30_555;

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast MDNS with explicit UdpDiagContext -> MdnsReply(170).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_101,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_MDNS,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_mdns(&explicit_mdns);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_101);
        assert_eq!(parsed.payload.len(), LAN_MDNS_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_MDNS_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_mdns_summary(parsed.payload).unwrap(),
            explicit_mdns
        );

        // 2. Broadcast MDNS with mdns = None -> coherent fallback from health.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_102,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_MDNS,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                66_666,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_mdns_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.discovery_enabled);
        assert!(!decoded_fb.has_latest);
        assert_eq!(decoded_fb.now_ms, 66_666);
        assert_eq!(decoded_fb.active_peers, snap.mdns_peers);
        assert_eq!(decoded_fb.stale_peers, 0);
        assert_eq!(decoded_fb.expired_peers, 0);

        // 3. Fallback via backwards-compatible handle_ethernet_frame when MDNS subsystem is off.
        let mut no_mdns_snap = snap;
        no_mdns_snap.active_subsystems &= !LAN_SUBSYSTEM_MDNS;
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &no_mdns_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN)
        );
        let parsed_off = parse_eth_ipv4_udp(&out[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        let decoded_off = decode_lan_mdns_summary(parsed_off.payload).unwrap();
        assert!(!decoded_off.discovery_enabled);
        assert!(!decoded_off.has_latest);
        assert_eq!(decoded_off.active_peers, 0);
        assert_eq!(decoded_off.now_ms, no_mdns_snap.captured_ms as u32);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing mdns_replies_sent.
        let mut small = [0u8; UDP_DIAG_MDNS_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().mdns_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 7 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&explicit_mdns);
        for (port_off, cmd, expected_ev) in [
            (
                20u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                21u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                22u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                23u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                24u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                25u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                26u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_100 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    77_100,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_MDNS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 9);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 10);
    }

    #[test]
    fn lan_arp_summary_from_cache_and_nla1_wire_roundtrip() {
        const ZERO: LanArpSummarySnapshot = LanArpSummarySnapshot::zero();
        const ZERO_FLAGS: u8 = ZERO.flags();
        assert_eq!(UDP_DIAG_CMD_ARPS, *b"ARPS");
        assert_eq!(LAN_ARP_SUMMARY_MAGIC, *b"NLA1");
        assert_eq!(LAN_ARP_SUMMARY_VERSION, 1);
        assert_eq!(LAN_ARP_SUMMARY_WIRE_LEN, 48);
        assert_eq!(UDP_DIAG_ARPS_REPLY_FRAME_LEN, 90);
        assert_eq!(ZERO, LanArpSummarySnapshot::default());
        assert_eq!(ZERO_FLAGS, 0);

        // 1. Disabled zero snapshot encodes and decodes cleanly.
        let mut wire = [0xAAu8; LAN_ARP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_arp_summary(&ZERO, &mut wire),
            Ok(LAN_ARP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], b"NLA1");
        assert_eq!(wire[4], 1);
        assert_eq!(wire[5], 0);
        assert_eq!(&wire[6..8], &[0, 0]);
        assert_eq!(&wire[30..32], &[0, 0]);
        assert_eq!(decode_lan_arp_summary(&wire), Ok(ZERO));

        // 2. Empty cache summary.
        let mut cache: ArpNeighborCache<4> = ArpNeighborCache::with_ttl_ms(60_000);
        let empty_snap = LanArpSummarySnapshot::from_cache(&cache, 1_234);
        assert!(empty_snap.cache_enabled);
        assert!(!empty_snap.has_latest);
        assert!(!empty_snap.latest_is_gratuitous);
        assert_eq!(empty_snap.now_ms, 1_234);
        assert_eq!(empty_snap.active_neighbors, 0);
        assert_eq!(empty_snap.stale_neighbors, 0);
        assert_eq!(empty_snap.expired_neighbors, 0);
        assert_eq!(empty_snap.capacity, 4);
        assert_eq!(empty_snap.default_ttl_ms, 60_000);
        assert_eq!(empty_snap.flags(), LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED);
        assert_eq!(
            encode_lan_arp_summary(&empty_snap, &mut wire),
            Ok(LAN_ARP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_arp_summary(&wire), Ok(empty_snap));

        // 3. Populated cache with active (fresh + stale), expired, and gratuitous latest entry.
        let _ = cache.upsert_with_ttl(PEER_IP, PEER_MAC, 1_000, 1_000, false); // stale at 1_800
        let _ = cache.upsert_with_ttl(OTHER_IP, OTHER_MAC, 1_000, 700, false); // expired at 1_800
        let latest_ip = Ipv4Addr::new(192, 168, 50, 88);
        let latest_mac = MacAddr::new([0x02, 0x33, 0x44, 0x55, 0x66, 0x77]);
        let _ = cache.upsert_with_ttl(latest_ip, latest_mac, 1_650, 2_000, true); // fresh + garp

        let live_snap = LanArpSummarySnapshot::from_cache(&cache, 1_800);
        assert!(live_snap.cache_enabled);
        assert!(live_snap.has_latest);
        assert!(live_snap.latest_is_gratuitous);
        assert_eq!(live_snap.now_ms, 1_800);
        assert_eq!(live_snap.active_neighbors, 2);
        assert_eq!(live_snap.stale_neighbors, 1);
        assert_eq!(live_snap.expired_neighbors, 1);
        assert_eq!(live_snap.capacity, 4);
        assert_eq!(live_snap.latest_ipv4, latest_ip);
        assert_eq!(live_snap.latest_mac, latest_mac);
        assert_eq!(live_snap.latest_age_ms, 150);
        assert_eq!(live_snap.latest_remaining_ttl_ms, 1_850);
        assert_eq!(live_snap.default_ttl_ms, 60_000);
        assert_eq!(
            live_snap.flags(),
            LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED
                | LAN_ARP_SUMMARY_FLAG_HAS_LATEST
                | LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS
        );

        assert_eq!(
            encode_lan_arp_summary(&live_snap, &mut wire),
            Ok(LAN_ARP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], b"NLA1");
        assert_eq!(wire[4], LAN_ARP_SUMMARY_VERSION);
        assert_eq!(wire[5], live_snap.flags());
        assert_eq!(&wire[6..8], &[0, 0]);
        assert_eq!(
            u32::from_le_bytes([wire[8], wire[9], wire[10], wire[11]]),
            1_800
        );
        assert_eq!(u16::from_le_bytes([wire[12], wire[13]]), 2);
        assert_eq!(u16::from_le_bytes([wire[14], wire[15]]), 1);
        assert_eq!(u16::from_le_bytes([wire[16], wire[17]]), 1);
        assert_eq!(u16::from_le_bytes([wire[18], wire[19]]), 4);
        assert_eq!(&wire[20..24], &latest_ip.octets());
        assert_eq!(&wire[24..30], &latest_mac.octets());
        assert_eq!(&wire[30..32], &[0, 0]);
        assert_eq!(
            u32::from_le_bytes([wire[32], wire[33], wire[34], wire[35]]),
            150
        );
        assert_eq!(
            u32::from_le_bytes([wire[36], wire[37], wire[38], wire[39]]),
            1_850
        );
        assert_eq!(
            u32::from_le_bytes([wire[40], wire[41], wire[42], wire[43]]),
            60_000
        );
        assert_eq!(
            u32::from_le_bytes([wire[44], wire[45], wire[46], wire[47]]),
            crc32c(&wire[..44])
        );
        assert_eq!(decode_lan_arp_summary(&wire), Ok(live_snap));
    }

    #[test]
    fn lan_arp_summary_fail_closed_rejections() {
        let resign_crc = |wire: &mut [u8; LAN_ARP_SUMMARY_WIRE_LEN]| {
            let crc = crc32c(&wire[..44]);
            wire[44..48].copy_from_slice(&crc.to_le_bytes());
        };

        let valid = LanArpSummarySnapshot {
            cache_enabled: true,
            now_ms: 9_000,
            active_neighbors: 2,
            stale_neighbors: 1,
            expired_neighbors: 1,
            capacity: 8,
            has_latest: true,
            latest_is_gratuitous: true,
            latest_ipv4: PEER_IP,
            latest_mac: PEER_MAC,
            latest_age_ms: 250,
            latest_remaining_ttl_ms: 299_750,
            default_ttl_ms: 300_000,
        };

        let mut wire = [0u8; LAN_ARP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_arp_summary(&valid, &mut wire),
            Ok(LAN_ARP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_arp_summary(&wire), Ok(valid));

        // Encode buffer too small.
        let mut small = [0u8; LAN_ARP_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_arp_summary(&valid, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Encode coherence rejections.
        let mut bad = valid;
        bad.stale_neighbors = 3; // stale > active
        assert_eq!(
            encode_lan_arp_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // !cache_enabled rejects any enabled/populated count/flag.
        for mutate in [
            |s: &mut LanArpSummarySnapshot| s.has_latest = true,
            |s: &mut LanArpSummarySnapshot| s.latest_is_gratuitous = true,
            |s: &mut LanArpSummarySnapshot| s.active_neighbors = 1,
            |s: &mut LanArpSummarySnapshot| s.stale_neighbors = 1,
            |s: &mut LanArpSummarySnapshot| s.expired_neighbors = 1,
            |s: &mut LanArpSummarySnapshot| s.capacity = 4,
        ] {
            let mut m = LanArpSummarySnapshot::zero();
            mutate(&mut m);
            assert_eq!(
                encode_lan_arp_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // has_latest requires cache_enabled && active_neighbors > 0.
        let mut bad = valid;
        bad.cache_enabled = false;
        assert_eq!(
            encode_lan_arp_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.active_neighbors = 0;
        bad.stale_neighbors = 0;
        assert_eq!(
            encode_lan_arp_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // !has_latest requires latest_is_gratuitous == false and latest_* fields zero/unspecified.
        let base_no_latest = LanArpSummarySnapshot {
            cache_enabled: true,
            now_ms: 5_000,
            capacity: 4,
            ..LanArpSummarySnapshot::zero()
        };
        assert_eq!(
            encode_lan_arp_summary(&base_no_latest, &mut wire),
            Ok(LAN_ARP_SUMMARY_WIRE_LEN)
        );
        for mutate in [
            |s: &mut LanArpSummarySnapshot| s.latest_is_gratuitous = true,
            |s: &mut LanArpSummarySnapshot| s.latest_ipv4 = PEER_IP,
            |s: &mut LanArpSummarySnapshot| s.latest_mac = PEER_MAC,
            |s: &mut LanArpSummarySnapshot| s.latest_age_ms = 1,
            |s: &mut LanArpSummarySnapshot| s.latest_remaining_ttl_ms = 1,
        ] {
            let mut m = base_no_latest;
            mutate(&mut m);
            assert_eq!(
                encode_lan_arp_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Re-encode valid payload for decode mutation checks.
        encode_lan_arp_summary(&valid, &mut wire).unwrap();

        // Decode length checks.
        assert_eq!(
            decode_lan_arp_summary(&wire[..LAN_ARP_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut oversized = [0u8; LAN_ARP_SUMMARY_WIRE_LEN + 1];
        oversized[..LAN_ARP_SUMMARY_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            decode_lan_arp_summary(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad magic.
        let mut bad_wire = wire;
        bad_wire[0] = b'X';
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version.
        let mut bad_wire = wire;
        bad_wire[4] = 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Unknown flag bits (bits 3..=7).
        for bit in 3..8 {
            let mut bad_wire = wire;
            bad_wire[5] |= 1 << bit;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_arp_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero reserved bytes [6..8] and [30..32].
        for reserved_idx in [6usize, 7, 30, 31] {
            let mut bad_wire = wire;
            bad_wire[reserved_idx] = 0x01;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_arp_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Incoherent counts/flags with valid CRC.
        let mut bad_wire = wire;
        bad_wire[14..16].copy_from_slice(&3u16.to_le_bytes()); // stale > active
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] = LAN_ARP_SUMMARY_FLAG_HAS_LATEST; // has_latest without cache_enabled
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] = LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED | LAN_ARP_SUMMARY_FLAG_LATEST_GRATUITOUS; // gratuitous without has_latest
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] = LAN_ARP_SUMMARY_FLAG_CACHE_ENABLED; // !has_latest with populated latest_*
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // CRC-32C mismatch.
        let mut bad_wire = wire;
        bad_wire[47] ^= 0x01;
        assert_eq!(
            decode_lan_arp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn udp_diag_arps_unicast_broadcast_fallback_and_all_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();

        let explicit_arp = LanArpSummarySnapshot {
            cache_enabled: true,
            now_ms: 55_555,
            active_neighbors: 3,
            stale_neighbors: 1,
            expired_neighbors: 1,
            capacity: 16,
            has_latest: true,
            latest_is_gratuitous: true,
            latest_ipv4: PEER_IP,
            latest_mac: PEER_MAC,
            latest_age_ms: 420,
            latest_remaining_ttl_ms: 299_580,
            default_ttl_ms: 300_000,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast ARPS with explicit UdpDiagContext -> ArpsReply(90).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_201,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_ARPS,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_arp(&explicit_arp);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_201);
        assert_eq!(parsed.payload.len(), LAN_ARP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_ARP_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_arp_summary(parsed.payload).unwrap(),
            explicit_arp
        );

        // 2. Broadcast ARPS with arp = None -> coherent fallback from health.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_202,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_ARPS,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                66_666,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_arp_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.cache_enabled);
        assert!(!decoded_fb.has_latest);
        assert!(!decoded_fb.latest_is_gratuitous);
        assert_eq!(decoded_fb.now_ms, 66_666);
        assert_eq!(decoded_fb.active_neighbors, snap.arp_neighbors);
        assert_eq!(decoded_fb.stale_neighbors, 0);
        assert_eq!(decoded_fb.expired_neighbors, 0);

        // 3. Fallback via backwards-compatible handle_ethernet_frame when ARP subsystem is off.
        let mut no_arp_snap = snap;
        no_arp_snap.active_subsystems &= !LAN_SUBSYSTEM_ARP;
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &no_arp_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN)
        );
        let parsed_off = parse_eth_ipv4_udp(&out[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        let decoded_off = decode_lan_arp_summary(parsed_off.payload).unwrap();
        assert!(!decoded_off.cache_enabled);
        assert!(!decoded_off.has_latest);
        assert_eq!(decoded_off.active_neighbors, 0);
        assert_eq!(decoded_off.now_ms, no_arp_snap.captured_ms as u32);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing arps_replies_sent.
        let mut small = [0u8; UDP_DIAG_ARPS_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().arps_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 8 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&explicit_arp);
        for (port_off, cmd, expected_ev) in [
            (
                30u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                31u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                32u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                33u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                34u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                35u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                36u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                37u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_200 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    77_100,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_ARPS_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 10);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 11);
    }

    #[test]
    fn lan_igmp_summary_encode_decode_roundtrip_and_from_client() {
        use crate::igmp::{
            IGMP_ALL_SYSTEMS_GROUP, build_igmpv2_query_frame, build_igmpv2_report_frame,
        };

        const ZERO_SNAP: LanIgmpSummarySnapshot = LanIgmpSummarySnapshot::zero();
        const ZERO_FLAGS: u8 = ZERO_SNAP.flags();
        assert_eq!(ZERO_SNAP, LanIgmpSummarySnapshot::default());
        assert_eq!(ZERO_FLAGS, 0);
        assert_eq!(ZERO_SNAP.listed_group_slice(), &[]);
        assert_eq!(LAN_IGMP_SUMMARY_WIRE_LEN, 64);
        assert_eq!(LAN_IGMP_SUMMARY_MAX_GROUPS, 4);
        assert_eq!(UDP_DIAG_IGMP_REPLY_FRAME_LEN, 106);

        let mut wire = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN];

        // 1. Disabled summary round-trip.
        let disabled = LanIgmpSummarySnapshot {
            now_ms: 4_321,
            ..LanIgmpSummarySnapshot::zero()
        };
        assert_eq!(
            encode_lan_igmp_summary(&disabled, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_IGMP_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_IGMP_SUMMARY_VERSION);
        assert_eq!(wire[5], 0);
        assert_eq!(wire[6], 0);
        assert_eq!(wire[7], 0);
        assert_eq!(&wire[18..20], &[0, 0]);
        assert_eq!(&wire[56..60], &[0, 0, 0, 0]);
        assert_eq!(decode_lan_igmp_summary(&wire), Ok(disabled));

        // 2. Empty enabled client round-trip.
        let mut client: IgmpV2Client<4> = IgmpV2Client::new();
        let empty_snap = LanIgmpSummarySnapshot::from_client(&client, 1_000);
        assert!(empty_snap.client_enabled);
        assert!(!empty_snap.truncated);
        assert_eq!(empty_snap.now_ms, 1_000);
        assert_eq!(empty_snap.active_groups, 0);
        assert_eq!(empty_snap.capacity, 4);
        assert_eq!(empty_snap.pending_leaves, 0);
        assert_eq!(empty_snap.listed_groups, 0);
        assert_eq!(empty_snap.listed_group_slice(), &[]);
        assert_eq!(
            encode_lan_igmp_summary(&empty_snap, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(wire[5], LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED);
        assert_eq!(decode_lan_igmp_summary(&wire), Ok(empty_snap));

        // 3. Active groups (1..=4), pending leaves, and protocol counters.
        let g1 = Ipv4Addr::new(239, 255, 10, 1);
        let g2 = Ipv4Addr::new(239, 255, 10, 2);
        let g3 = Ipv4Addr::new(239, 255, 10, 3);
        let g4 = Ipv4Addr::new(224, 0, 0, 251);
        let g5 = Ipv4Addr::new(239, 255, 10, 5);
        let mut frame = [0u8; 64];

        client.join_group(g1, 1_100).unwrap();
        let _ = client
            .poll_tx(LOCAL_MAC, LOCAL_IP, 1_100, &mut frame)
            .unwrap();
        assert_eq!(
            LanIgmpSummarySnapshot::from_client(&client, 1_150).listed_group_slice(),
            &[g1]
        );

        client.join_group(g2, 1_200).unwrap();
        client.join_group(g3, 1_200).unwrap();
        // Trigger a General Query, a peer report suppression, and a malformed frame.
        let q_len =
            build_igmpv2_query_frame(PEER_MAC, PEER_IP, Ipv4Addr::UNSPECIFIED, 20, 1, &mut frame)
                .unwrap();
        let _ = client.handle_ethernet_frame(&frame[..q_len], Some(LOCAL_IP), 1_250);
        let r_len = build_igmpv2_report_frame(PEER_MAC, PEER_IP, g2, 2, &mut frame).unwrap();
        let _ = client.handle_ethernet_frame(&frame[..r_len], Some(LOCAL_IP), 1_260);
        frame[41] ^= 0xFF;
        let _ = client.handle_ethernet_frame(&frame[..r_len], Some(LOCAL_IP), 1_270);

        // Leave g2 (creates pending leave) and drain it, then leave g3 (kept pending).
        assert!(client.leave_group(g2));
        let _ = client
            .poll_tx(LOCAL_MAC, LOCAL_IP, 1_280, &mut frame)
            .unwrap();
        assert!(client.leave_group(g3));
        assert_eq!(client.pending_leave_count(), 1);
        client.join_group(g4, 1_300).unwrap();

        let live_snap = LanIgmpSummarySnapshot::from_client(&client, 1_400);
        assert!(live_snap.client_enabled);
        assert!(!live_snap.truncated);
        assert_eq!(live_snap.now_ms, 1_400);
        assert_eq!(live_snap.active_groups, 2);
        assert_eq!(live_snap.capacity, 4);
        assert_eq!(live_snap.pending_leaves, 1);
        assert_eq!(live_snap.reports_sent, 1);
        assert_eq!(live_snap.leaves_sent, 1);
        assert_eq!(live_snap.queries_received, 1);
        assert_eq!(live_snap.reports_suppressed, 1);
        assert_eq!(live_snap.rejected_malformed, 1);
        assert_eq!(live_snap.listed_groups, 2);
        assert_eq!(live_snap.listed_group_slice(), &[g1, g4]);
        assert_eq!(live_snap.groups[2], Ipv4Addr::UNSPECIFIED);
        assert_eq!(live_snap.groups[3], Ipv4Addr::UNSPECIFIED);

        assert_eq!(
            encode_lan_igmp_summary(&live_snap, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_IGMP_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_IGMP_SUMMARY_VERSION);
        assert_eq!(wire[5], LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED);
        assert_eq!(wire[6], 2);
        assert_eq!(wire[7], 0);
        assert_eq!(
            u32::from_le_bytes([wire[8], wire[9], wire[10], wire[11]]),
            1_400
        );
        assert_eq!(u16::from_le_bytes([wire[12], wire[13]]), 2);
        assert_eq!(u16::from_le_bytes([wire[14], wire[15]]), 4);
        assert_eq!(u16::from_le_bytes([wire[16], wire[17]]), 1);
        assert_eq!(&wire[18..20], &[0, 0]);
        assert_eq!(
            u32::from_le_bytes([wire[20], wire[21], wire[22], wire[23]]),
            1
        );
        assert_eq!(
            u32::from_le_bytes([wire[24], wire[25], wire[26], wire[27]]),
            1
        );
        assert_eq!(
            u32::from_le_bytes([wire[28], wire[29], wire[30], wire[31]]),
            1
        );
        assert_eq!(
            u32::from_le_bytes([wire[32], wire[33], wire[34], wire[35]]),
            1
        );
        assert_eq!(
            u32::from_le_bytes([wire[36], wire[37], wire[38], wire[39]]),
            1
        );
        assert_eq!(&wire[40..44], &g1.octets());
        assert_eq!(&wire[44..48], &g4.octets());
        assert_eq!(&wire[48..52], &[0, 0, 0, 0]);
        assert_eq!(&wire[52..56], &[0, 0, 0, 0]);
        assert_eq!(&wire[56..60], &[0, 0, 0, 0]);
        assert_eq!(
            u32::from_le_bytes([wire[60], wire[61], wire[62], wire[63]]),
            crc32c(&wire[..60])
        );
        assert_eq!(decode_lan_igmp_summary(&wire), Ok(live_snap));

        // 4. Truncated >4 groups on custom IgmpV2Client<6>.
        let mut big_client: IgmpV2Client<6> = IgmpV2Client::new();
        for g in [g1, g2, g3, g4, g5] {
            big_client.join_group(g, 2_000).unwrap();
        }
        assert_eq!(
            big_client.join_group(IGMP_ALL_SYSTEMS_GROUP, 2_000),
            Err(Status::INVALID_ARGUMENT)
        );
        let trunc_snap = LanIgmpSummarySnapshot::from_client(&big_client, 2_100);
        assert!(trunc_snap.client_enabled);
        assert!(trunc_snap.truncated);
        assert_eq!(
            trunc_snap.flags(),
            LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED | LAN_IGMP_SUMMARY_FLAG_TRUNCATED
        );
        assert_eq!(trunc_snap.active_groups, 5);
        assert_eq!(trunc_snap.capacity, 6);
        assert_eq!(trunc_snap.listed_groups, 4);
        assert_eq!(trunc_snap.listed_group_slice(), &[g1, g2, g3, g4]);
        assert_eq!(
            encode_lan_igmp_summary(&trunc_snap, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_igmp_summary(&wire), Ok(trunc_snap));
    }

    #[test]
    fn lan_igmp_summary_fail_closed_rejections() {
        use crate::igmp::IGMP_ALL_SYSTEMS_GROUP;

        let resign_crc = |wire: &mut [u8; LAN_IGMP_SUMMARY_WIRE_LEN]| {
            let crc = crc32c(&wire[..60]);
            wire[60..64].copy_from_slice(&crc.to_le_bytes());
        };

        let g1 = Ipv4Addr::new(239, 255, 1, 1);
        let g2 = Ipv4Addr::new(239, 255, 1, 2);
        let g3 = Ipv4Addr::new(239, 255, 1, 3);
        let g4 = Ipv4Addr::new(239, 255, 1, 4);

        let valid = LanIgmpSummarySnapshot {
            client_enabled: true,
            truncated: false,
            now_ms: 9_000,
            active_groups: 2,
            capacity: 4,
            pending_leaves: 1,
            reports_sent: 5,
            leaves_sent: 2,
            queries_received: 3,
            reports_suppressed: 1,
            rejected_malformed: 1,
            listed_groups: 2,
            groups: [g1, g2, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED],
        };

        let mut wire = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_igmp_summary(&valid, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_igmp_summary(&wire), Ok(valid));

        // Encode buffer too small.
        let mut small = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_igmp_summary(&valid, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Encode coherence rejections.
        let mut bad = valid;
        bad.listed_groups = 5; // > LAN_IGMP_SUMMARY_MAX_GROUPS
        bad.active_groups = 5;
        assert_eq!(
            encode_lan_igmp_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.active_groups = 1; // listed_groups (2) > active_groups (1)
        assert_eq!(
            encode_lan_igmp_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // !client_enabled rejects truncated, listed_groups, active_groups, capacity, pending_leaves.
        let disabled_mutators: [fn(&mut LanIgmpSummarySnapshot); 5] = [
            |s| s.truncated = true,
            |s| {
                s.listed_groups = 1;
                s.active_groups = 1;
                s.groups[0] = Ipv4Addr::new(239, 255, 1, 1);
            },
            |s| s.active_groups = 1,
            |s| s.capacity = 4,
            |s| s.pending_leaves = 1,
        ];
        for mutate in disabled_mutators {
            let mut m = LanIgmpSummarySnapshot::zero();
            mutate(&mut m);
            assert_eq!(
                encode_lan_igmp_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // truncated requires client_enabled && active_groups > 4 && listed_groups == 4.
        let valid_trunc = LanIgmpSummarySnapshot {
            client_enabled: true,
            truncated: true,
            now_ms: 9_100,
            active_groups: 5,
            capacity: 6,
            pending_leaves: 0,
            reports_sent: 0,
            leaves_sent: 0,
            queries_received: 0,
            reports_suppressed: 0,
            rejected_malformed: 0,
            listed_groups: 4,
            groups: [g1, g2, g3, g4],
        };
        assert_eq!(
            encode_lan_igmp_summary(&valid_trunc, &mut wire),
            Ok(LAN_IGMP_SUMMARY_WIRE_LEN)
        );

        let mut bad_trunc = valid_trunc;
        bad_trunc.active_groups = 4; // not > 4
        assert_eq!(
            encode_lan_igmp_summary(&bad_trunc, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_trunc = valid_trunc;
        bad_trunc.listed_groups = 3; // not == 4
        bad_trunc.groups[3] = Ipv4Addr::UNSPECIFIED;
        assert_eq!(
            encode_lan_igmp_summary(&bad_trunc, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-joinable IP in active group slot (all-systems 224.0.0.1, unicast, unspecified).
        for bad_ip in [IGMP_ALL_SYSTEMS_GROUP, PEER_IP, Ipv4Addr::UNSPECIFIED] {
            let mut m = valid;
            m.groups[1] = bad_ip;
            assert_eq!(
                encode_lan_igmp_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero IP in unused trailing slot.
        let mut bad_trailing = valid;
        bad_trailing.groups[2] = g3;
        assert_eq!(
            encode_lan_igmp_summary(&bad_trailing, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Re-encode valid payload for decode mutation checks.
        encode_lan_igmp_summary(&valid, &mut wire).unwrap();

        // Decode length checks.
        assert_eq!(
            decode_lan_igmp_summary(&wire[..LAN_IGMP_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut oversized = [0u8; LAN_IGMP_SUMMARY_WIRE_LEN + 1];
        oversized[..LAN_IGMP_SUMMARY_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            decode_lan_igmp_summary(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad magic.
        let mut bad_wire = wire;
        bad_wire[0] = b'X';
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version.
        let mut bad_wire = wire;
        bad_wire[4] = 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Unknown flag bits (bits 2..=7).
        for bit in 2..8 {
            let mut bad_wire = wire;
            bad_wire[5] |= 1 << bit;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_igmp_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero reserved bytes [7], [18..20], and [56..60].
        for reserved_idx in [7usize, 18, 19, 56, 57, 58, 59] {
            let mut bad_wire = wire;
            bad_wire[reserved_idx] = 0x01;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_igmp_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Invalid listed_groups (> 4) with valid CRC.
        let mut bad_wire = wire;
        bad_wire[6] = 5;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Incoherent truncated flag with valid CRC.
        let mut bad_wire = wire;
        bad_wire[5] = LAN_IGMP_SUMMARY_FLAG_CLIENT_ENABLED | LAN_IGMP_SUMMARY_FLAG_TRUNCATED;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-joinable IP in active group slot with valid CRC.
        let mut bad_wire = wire;
        bad_wire[40..44].copy_from_slice(&IGMP_ALL_SYSTEMS_GROUP.octets());
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero IP in unused trailing slot with valid CRC.
        let mut bad_wire = wire;
        bad_wire[52..56].copy_from_slice(&g4.octets());
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // CRC-32C mismatch.
        let mut bad_wire = wire;
        bad_wire[63] ^= 0x01;
        assert_eq!(
            decode_lan_igmp_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn udp_diag_igmp_unicast_broadcast_fallback_and_all_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let mut snap = sample_health();
        snap.active_subsystems |= LAN_SUBSYSTEM_IGMP;
        snap.igmp_groups = 6;

        let g1 = Ipv4Addr::new(239, 255, 42, 1);
        let g2 = Ipv4Addr::new(239, 255, 42, 2);
        let explicit_igmp = LanIgmpSummarySnapshot {
            client_enabled: true,
            truncated: false,
            now_ms: 55_555,
            active_groups: 2,
            capacity: 4,
            pending_leaves: 1,
            reports_sent: 4,
            leaves_sent: 1,
            queries_received: 2,
            reports_suppressed: 1,
            rejected_malformed: 0,
            listed_groups: 2,
            groups: [g1, g2, Ipv4Addr::UNSPECIFIED, Ipv4Addr::UNSPECIFIED],
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast IGMP with explicit UdpDiagContext -> IgmpReply(106).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_301,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_IGMP,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_igmp(&explicit_igmp);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_301);
        assert_eq!(parsed.payload.len(), LAN_IGMP_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_IGMP_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_igmp_summary(parsed.payload).unwrap(),
            explicit_igmp
        );

        // 2. Broadcast IGMP with igmp = None and health.igmp_groups = 6 (> 4) -> coherent fallback.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_302,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_IGMP,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                66_666,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_igmp_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.client_enabled);
        assert!(!decoded_fb.truncated);
        assert_eq!(decoded_fb.now_ms, 66_666);
        assert_eq!(decoded_fb.active_groups, 6);
        assert_eq!(decoded_fb.listed_groups, 0);
        assert_eq!(decoded_fb.listed_group_slice(), &[]);

        // 3. Fallback via backwards-compatible handle_ethernet_frame when IGMP subsystem is off.
        let mut no_igmp_snap = snap;
        no_igmp_snap.active_subsystems &= !LAN_SUBSYSTEM_IGMP;
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &no_igmp_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN)
        );
        let parsed_off = parse_eth_ipv4_udp(&out[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        let decoded_off = decode_lan_igmp_summary(parsed_off.payload).unwrap();
        assert!(!decoded_off.client_enabled);
        assert!(!decoded_off.truncated);
        assert_eq!(decoded_off.active_groups, 0);
        assert_eq!(decoded_off.listed_groups, 0);
        assert_eq!(decoded_off.now_ms, no_igmp_snap.captured_ms as u32);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing igmp_replies_sent.
        let mut small = [0u8; UDP_DIAG_IGMP_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                77_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().igmp_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 9 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let arp = LanArpSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&arp)
            .with_igmp(&explicit_igmp);
        for (port_off, cmd, expected_ev) in [
            (
                40u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                41u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                42u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                43u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                44u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                45u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                46u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                47u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
            (
                48u16,
                UDP_DIAG_CMD_IGMP,
                UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_300 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    77_100,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_IGMP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 11);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 1);
        assert_eq!(resp.stats().igmp_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 12);
    }

    #[test]
    fn lan_secu_summary_roundtrip_and_from_sources() {
        use crate::acd::{AcdDefensePolicy, AcdRxEvent, build_acd_announcement_frame};
        use crate::wol::{WOL_UDP_PORT, WolPassword, build_wol_l2_frame, build_wol_udp_frame};

        assert_eq!(UDP_DIAG_SECU_REPLY_FRAME_LEN, 106);

        // 1. AcdStateCode round-trip and conversion from AcdState.
        for (raw, code) in [
            (0u8, AcdStateCode::Disabled),
            (1, AcdStateCode::Idle),
            (2, AcdStateCode::Probing),
            (3, AcdStateCode::Announcing),
            (4, AcdStateCode::Active),
            (5, AcdStateCode::Conflicted),
        ] {
            assert_eq!(AcdStateCode::from_u8(raw), Some(code));
            assert_eq!(code.to_u8(), raw);
        }
        assert_eq!(AcdStateCode::from_u8(6), None);
        assert_eq!(AcdStateCode::from_u8(u8::MAX), None);
        assert_eq!(AcdStateCode::from_acd_state(None), AcdStateCode::Disabled);
        assert_eq!(
            AcdStateCode::from_acd_state(Some(AcdState::Idle)),
            AcdStateCode::Idle
        );
        assert_eq!(
            AcdStateCode::from_acd_state(Some(AcdState::Probing { probes_sent: 2 })),
            AcdStateCode::Probing
        );
        assert_eq!(
            AcdStateCode::from_acd_state(Some(AcdState::Announcing {
                announcements_sent: 1,
            })),
            AcdStateCode::Announcing
        );
        assert_eq!(
            AcdStateCode::from_acd_state(Some(AcdState::Active)),
            AcdStateCode::Active
        );
        assert_eq!(
            AcdStateCode::from_acd_state(Some(AcdState::Conflicted { peer_mac: PEER_MAC })),
            AcdStateCode::Conflicted
        );

        // 2. All-disabled summary round-trip.
        let disabled = LanSecuSummarySnapshot::from_sources(None, None, None, 4_200);
        assert_eq!(disabled.now_ms, 4_200);
        assert!(!disabled.wol_enabled);
        assert!(!disabled.acd_enabled);
        assert!(!disabled.acl_enabled);
        assert_eq!(disabled.acd_state, AcdStateCode::Disabled);
        assert_eq!(disabled.acd_candidate_ip, None);
        assert_eq!(disabled.flags(), 0);
        assert_eq!(disabled.acl_total_denied(), 0);

        let mut wire = [0u8; LAN_SECU_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_secu_summary(&disabled, &mut wire),
            Ok(LAN_SECU_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_SECU_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_SECU_SUMMARY_VERSION);
        assert_eq!(wire[5], 0);
        assert_eq!(wire[6], 0);
        assert_eq!(wire[7], 0);
        assert_eq!(decode_lan_secu_summary(&wire), Ok(disabled));

        // 3. Active WoL + ACD conflicted + ACL denials built via from_sources.
        let pw = WolPassword::Len4([0x12, 0x34, 0x56, 0x78]);
        let bad_pw = WolPassword::Len4([0x99, 0x88, 0x77, 0x66]);
        let mut wol = WolDetector::new(LOCAL_MAC).with_password(pw);
        let mut frame = [0u8; 256];

        let l2_len = build_wol_l2_frame(PEER_MAC, LOCAL_MAC, pw, &mut frame).unwrap();
        assert!(wol.handle_ethernet_frame(&frame[..l2_len]).is_some());
        let udp_len = build_wol_udp_frame(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            WOL_UDP_PORT,
            LOCAL_MAC,
            pw,
            &mut frame,
        )
        .unwrap();
        assert!(wol.handle_ethernet_frame(&frame[..udp_len]).is_some());
        let bad_len = build_wol_l2_frame(PEER_MAC, LOCAL_MAC, bad_pw, &mut frame).unwrap();
        assert!(wol.handle_ethernet_frame(&frame[..bad_len]).is_none());

        let mut acd = AcdMonitor::new(LOCAL_MAC).with_policy(AcdDefensePolicy::DefendOnce);
        acd.start_active(LOCAL_IP, 1_000).unwrap();
        let mut arp_buf = [0u8; 64];
        let mut acd_out = [0u8; 64];
        let conflict_len = build_acd_announcement_frame(PEER_MAC, LOCAL_IP, &mut arp_buf).unwrap();
        assert!(matches!(
            acd.handle_ethernet_frame(&arp_buf[..conflict_len], 2_000, &mut acd_out),
            Ok(AcdRxEvent::Defend(_))
        ));
        assert!(matches!(
            acd.handle_ethernet_frame(&arp_buf[..conflict_len], 3_000, &mut acd_out),
            Ok(AcdRxEvent::Retreat { .. })
        ));

        let mut acl = NetAclFilter::lan_only();
        acl.allow_udp_port(DEFAULT_UDP_DIAG_PORT).unwrap();
        // 1 allowed LAN diag frame.
        let ok_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            41_000,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SECU,
            &mut frame,
        );
        assert!(acl.is_allowed(&frame[..ok_len]));
        // 1 denied IP (public source IP).
        let ext_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            Ipv4Addr::new(198, 51, 100, 7),
            LOCAL_IP,
            41_001,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SECU,
            &mut frame,
        );
        assert!(!acl.is_allowed(&frame[..ext_len]));
        // 1 denied port (disallowed UDP port).
        let port_len = build_req(
            PEER_MAC, LOCAL_MAC, PEER_IP, LOCAL_IP, 41_002, 9_999, b"nope", &mut frame,
        );
        assert!(!acl.is_allowed(&frame[..port_len]));
        // 1 denied malformed (truncated frame).
        assert!(!acl.is_allowed(&[0u8; 10]));

        let live = LanSecuSummarySnapshot::from_sources(Some(&wol), Some(&acd), Some(&acl), 9_876);
        assert!(live.wol_enabled);
        assert!(live.acd_enabled);
        assert!(live.acl_enabled);
        assert_eq!(live.acd_state, AcdStateCode::Conflicted);
        assert_eq!(live.now_ms, 9_876);
        assert_eq!(live.wol_wakes_matched, 2);
        assert_eq!(live.wol_l2_wakes_matched, 1);
        assert_eq!(live.wol_udp_wakes_matched, 1);
        assert_eq!(live.wol_rejected_bad_password, 1);
        assert_eq!(live.acd_conflicts_detected, 2);
        assert_eq!(live.acd_defenses_sent, 1);
        assert_eq!(live.acd_retreats, 1);
        assert_eq!(live.acl_inspected, 4);
        assert_eq!(live.acl_denied_ip, 1);
        assert_eq!(live.acl_denied_port, 1);
        assert_eq!(live.acl_denied_malformed, 1);
        assert_eq!(live.acl_total_denied(), 3);
        assert_eq!(live.acd_candidate_ip, Some(LOCAL_IP));
        assert_eq!(
            live.flags(),
            LAN_SECU_SUMMARY_FLAG_WOL_ENABLED
                | LAN_SECU_SUMMARY_FLAG_ACD_ENABLED
                | LAN_SECU_SUMMARY_FLAG_ACL_ENABLED
                | LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP
        );

        assert_eq!(
            encode_lan_secu_summary(&live, &mut wire),
            Ok(LAN_SECU_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_SECU_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_SECU_SUMMARY_VERSION);
        assert_eq!(wire[5], live.flags());
        assert_eq!(wire[6], AcdStateCode::Conflicted.to_u8());
        assert_eq!(wire[7], 0);
        assert_eq!(&wire[8..12], &9_876u32.to_le_bytes());
        assert_eq!(&wire[12..16], &2u32.to_le_bytes());
        assert_eq!(&wire[16..20], &1u32.to_le_bytes());
        assert_eq!(&wire[20..24], &1u32.to_le_bytes());
        assert_eq!(&wire[24..28], &1u32.to_le_bytes());
        assert_eq!(&wire[28..32], &2u32.to_le_bytes());
        assert_eq!(&wire[32..36], &1u32.to_le_bytes());
        assert_eq!(&wire[36..40], &1u32.to_le_bytes());
        assert_eq!(&wire[40..44], &4u32.to_le_bytes());
        assert_eq!(&wire[44..48], &1u32.to_le_bytes());
        assert_eq!(&wire[48..52], &1u32.to_le_bytes());
        assert_eq!(&wire[52..56], &1u32.to_le_bytes());
        assert_eq!(&wire[56..60], &LOCAL_IP.octets());
        assert_eq!(decode_lan_secu_summary(&wire), Ok(live));
    }

    #[test]
    fn lan_secu_summary_fail_closed_validation() {
        let resign_crc = |buf: &mut [u8; LAN_SECU_SUMMARY_WIRE_LEN]| {
            let c = crc32c(&buf[..60]);
            buf[60..64].copy_from_slice(&c.to_le_bytes());
        };

        let valid = LanSecuSummarySnapshot {
            wol_enabled: true,
            acd_enabled: true,
            acl_enabled: true,
            acd_state: AcdStateCode::Active,
            now_ms: 12_345,
            wol_wakes_matched: 3,
            wol_l2_wakes_matched: 2,
            wol_udp_wakes_matched: 1,
            wol_rejected_bad_password: 1,
            acd_conflicts_detected: 2,
            acd_defenses_sent: 1,
            acd_retreats: 0,
            acl_inspected: 20,
            acl_denied_ip: 2,
            acl_denied_port: 3,
            acl_denied_malformed: 1,
            acd_candidate_ip: Some(LOCAL_IP),
        };

        let mut wire = [0u8; LAN_SECU_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_secu_summary(&valid, &mut wire),
            Ok(LAN_SECU_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_secu_summary(&wire), Ok(valid));

        // Encode buffer too small.
        let mut small = [0u8; LAN_SECU_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_secu_summary(&valid, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Encode coherence rejections: unspecified candidate IP.
        let mut bad = valid;
        bad.acd_candidate_ip = Some(Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            encode_lan_secu_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Encode coherence rejections: acd_enabled with Disabled state.
        let mut bad = valid;
        bad.acd_state = AcdStateCode::Disabled;
        assert_eq!(
            encode_lan_secu_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Encode coherence rejections: disabled subsystem with non-zero state/counters/IP.
        let disabled_mutators: [fn(&mut LanSecuSummarySnapshot); 13] = [
            |s| s.wol_wakes_matched = 1,
            |s| s.wol_l2_wakes_matched = 1,
            |s| s.wol_udp_wakes_matched = 1,
            |s| s.wol_rejected_bad_password = 1,
            |s| s.acd_state = AcdStateCode::Idle,
            |s| s.acd_candidate_ip = Some(LOCAL_IP),
            |s| s.acd_conflicts_detected = 1,
            |s| s.acd_defenses_sent = 1,
            |s| s.acd_retreats = 1,
            |s| s.acl_inspected = 1,
            |s| s.acl_denied_ip = 1,
            |s| s.acl_denied_port = 1,
            |s| s.acl_denied_malformed = 1,
        ];
        for mutate in disabled_mutators {
            let mut m = LanSecuSummarySnapshot::zero();
            mutate(&mut m);
            assert_eq!(
                encode_lan_secu_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Re-encode valid payload for decode mutation checks.
        encode_lan_secu_summary(&valid, &mut wire).unwrap();

        // Decode length checks.
        assert_eq!(
            decode_lan_secu_summary(&wire[..LAN_SECU_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut oversized = [0u8; LAN_SECU_SUMMARY_WIRE_LEN + 1];
        oversized[..LAN_SECU_SUMMARY_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            decode_lan_secu_summary(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad magic.
        let mut bad_wire = wire;
        bad_wire[0] = b'X';
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version.
        let mut bad_wire = wire;
        bad_wire[4] = 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Unknown flag bits (bits 4..=7).
        for bit in 4..8 {
            let mut bad_wire = wire;
            bad_wire[5] |= 1 << bit;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_secu_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Invalid acd_state (> 5).
        for bad_state in [6u8, 7, 255] {
            let mut bad_wire = wire;
            bad_wire[6] = bad_state;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_secu_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero reserved byte [7].
        let mut bad_wire = wire;
        bad_wire[7] = 1;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // HAS_CANDIDATE_IP set with [0; 4] candidate IP.
        let mut bad_wire = wire;
        bad_wire[56..60].fill(0);
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // HAS_CANDIDATE_IP clear with non-zero [56..60].
        let mut bad_wire = wire;
        bad_wire[5] &= !LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Disabled subsystem with non-zero counters/state on wire with valid CRC.
        let mut bad_wire = wire;
        bad_wire[5] &= !LAN_SECU_SUMMARY_FLAG_WOL_ENABLED;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] &= !LAN_SECU_SUMMARY_FLAG_ACL_ENABLED;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_wire = wire;
        bad_wire[5] &=
            !(LAN_SECU_SUMMARY_FLAG_ACD_ENABLED | LAN_SECU_SUMMARY_FLAG_ACD_HAS_CANDIDATE_IP);
        bad_wire[6] = AcdStateCode::Disabled.to_u8();
        bad_wire[56..60].fill(0);
        resign_crc(&mut bad_wire);
        // acd_conflicts_detected and acd_defenses_sent are still non-zero -> rejected.
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // CRC-32C mismatch.
        let mut bad_wire = wire;
        bad_wire[63] ^= 0x01;
        assert_eq!(
            decode_lan_secu_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn udp_diag_secu_unicast_broadcast_fallback_and_all_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let mut snap = sample_health();
        snap.active_subsystems |= LAN_SUBSYSTEM_WOL | LAN_SUBSYSTEM_ACD | LAN_SUBSYSTEM_ACL;
        snap.wol_wakes_matched = 4;
        snap.acd_state = Some(AcdState::Conflicted { peer_mac: PEER_MAC });
        snap.acd_conflicts = 3;
        snap.acd_retreats = 1;
        snap.acl_denied = 7;

        let explicit_secu = LanSecuSummarySnapshot {
            wol_enabled: true,
            acd_enabled: true,
            acl_enabled: true,
            acd_state: AcdStateCode::Active,
            now_ms: 44_444,
            wol_wakes_matched: 5,
            wol_l2_wakes_matched: 3,
            wol_udp_wakes_matched: 2,
            wol_rejected_bad_password: 1,
            acd_conflicts_detected: 2,
            acd_defenses_sent: 2,
            acd_retreats: 0,
            acl_inspected: 50,
            acl_denied_ip: 4,
            acl_denied_port: 2,
            acl_denied_malformed: 1,
            acd_candidate_ip: Some(LOCAL_IP),
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast SECU with explicit UdpDiagContext -> SecuReply(106).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_401,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SECU,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_secu(&explicit_secu);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                44_444,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_SECU_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_401);
        assert_eq!(parsed.payload.len(), LAN_SECU_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_SECU_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_secu_summary(parsed.payload).unwrap(),
            explicit_secu
        );

        // 2. Broadcast SECU with secu = None -> coherent fallback from health.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_402,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SECU,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_SECU_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_secu_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.wol_enabled);
        assert!(decoded_fb.acd_enabled);
        assert!(decoded_fb.acl_enabled);
        assert_eq!(decoded_fb.acd_state, AcdStateCode::Conflicted);
        assert_eq!(decoded_fb.now_ms, 55_555);
        assert_eq!(decoded_fb.wol_wakes_matched, 4);
        assert_eq!(decoded_fb.acd_conflicts_detected, 3);
        assert_eq!(decoded_fb.acd_retreats, 1);
        assert_eq!(decoded_fb.acl_denied_ip, 7);
        assert_eq!(decoded_fb.acd_candidate_ip, None);

        // 3. Fallback when ACD bit is set but health.acd_state is None -> AcdStateCode::Idle.
        let mut idle_acd_snap = snap;
        idle_acd_snap.acd_state = None;
        let ctx_idle_fb = UdpDiagContext::new(&idle_acd_snap);
        let ev_idle = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                56_000,
                &ctx_idle_fb,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_idle,
            UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN)
        );
        let decoded_idle = decode_lan_secu_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_SECU_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert!(decoded_idle.acd_enabled);
        assert_eq!(decoded_idle.acd_state, AcdStateCode::Idle);

        // 4. Fallback via backwards-compatible handle_ethernet_frame when WoL/ACD/ACL are off.
        let mut off_snap = snap;
        off_snap.active_subsystems &= !(LAN_SUBSYSTEM_WOL | LAN_SUBSYSTEM_ACD | LAN_SUBSYSTEM_ACL);
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &off_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN)
        );
        let decoded_off = decode_lan_secu_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_SECU_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert!(!decoded_off.wol_enabled);
        assert!(!decoded_off.acd_enabled);
        assert!(!decoded_off.acl_enabled);
        assert_eq!(decoded_off.acd_state, AcdStateCode::Disabled);
        assert_eq!(decoded_off.wol_wakes_matched, 0);
        assert_eq!(decoded_off.acd_conflicts_detected, 0);
        assert_eq!(decoded_off.acd_retreats, 0);
        assert_eq!(decoded_off.acl_denied_ip, 0);
        assert_eq!(decoded_off.now_ms, off_snap.captured_ms as u32);

        // 5. BUFFER_TOO_SMALL increments buffer_too_small without advancing secu_replies_sent.
        let mut small = [0u8; UDP_DIAG_SECU_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                60_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().secu_replies_sent, 4);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 6. All 10 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let arp = LanArpSummarySnapshot::zero();
        let igmp = LanIgmpSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&arp)
            .with_igmp(&igmp)
            .with_secu(&explicit_secu);
        for (port_off, cmd, expected_ev) in [
            (
                50u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                51u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                52u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                53u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                54u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                55u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                56u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                57u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
            (
                58u16,
                UDP_DIAG_CMD_IGMP,
                UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN),
            ),
            (
                59u16,
                UDP_DIAG_CMD_SECU,
                UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_400 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    61_000,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_SECU_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 13);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 1);
        assert_eq!(resp.stats().igmp_replies_sent, 1);
        assert_eq!(resp.stats().secu_replies_sent, 5);
        assert_eq!(resp.stats().total_replies_sent(), 14);
    }

    #[test]
    fn lan_beacon_summary_const_zero_and_live_endpoints_roundtrip() {
        use crate::udp_beacon::build_udp_beacon_frame;

        const ZERO: LanBeaconSummarySnapshot = LanBeaconSummarySnapshot::zero();
        let zero = LanBeaconSummarySnapshot::default();
        assert_eq!(ZERO, zero);
        assert_eq!(LAN_BEACON_SUMMARY_MAGIC, *b"NLB1");
        assert_eq!(LAN_BEACON_SUMMARY_VERSION, 1);
        assert_eq!(LAN_BEACON_SUMMARY_WIRE_LEN, 64);
        assert_eq!(UDP_DIAG_BEAC_REPLY_FRAME_LEN, 106);
        assert_eq!(zero.flags(), 0);
        assert!(!zero.tx_enabled);
        assert!(!zero.rx_enabled);
        assert!(!zero.has_last_peer);
        assert_eq!(zero.rx_last_src_ip, Ipv4Addr::UNSPECIFIED);

        // Both endpoints disabled via from_endpoints.
        let disabled = LanBeaconSummarySnapshot::from_endpoints::<64>(None, None, 1_234);
        assert_eq!(disabled.now_ms, 1_234);
        assert!(!disabled.tx_enabled);
        assert!(!disabled.rx_enabled);
        assert!(!disabled.has_last_peer);
        assert_eq!(disabled.flags(), 0);

        let mut wire = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_beacon_summary(&disabled, &mut wire),
            Ok(LAN_BEACON_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_beacon_summary(&wire), Ok(disabled));

        // RX enabled with zero accepted frames -> has_last_peer is false.
        let rx_idle = UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1");
        let idle_snap = LanBeaconSummarySnapshot::from_endpoints::<64>(None, Some(&rx_idle), 2_000);
        assert!(!idle_snap.tx_enabled);
        assert!(idle_snap.rx_enabled);
        assert!(!idle_snap.has_last_peer);
        assert_eq!(idle_snap.rx_dst_port, 5_820);
        assert_eq!(idle_snap.rx_last_src_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(idle_snap.flags(), LAN_BEACON_SUMMARY_FLAG_RX_ENABLED);
        assert_eq!(
            encode_lan_beacon_summary(&idle_snap, &mut wire),
            Ok(LAN_BEACON_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_beacon_summary(&wire), Ok(idle_snap));

        // Live TX + RX endpoints with sends, skipped/too-small, accepted, bad magic, malformed.
        let mut tx: UdpBroadcastBeacon<64> =
            UdpBroadcastBeacon::broadcast(LOCAL_MAC, Ipv4Addr::UNSPECIFIED, 5_820, 1_500);
        tx.set_payload(b"NLH1-payload-1").unwrap();
        let mut frame = [0u8; 256];
        // 1 skipped_not_ready (source IP unspecified).
        assert_eq!(tx.poll_tx(1_000, &mut frame), Ok(None));
        tx.set_source_ip(LOCAL_IP);
        // 1 buffer_too_small.
        let mut tiny = [0u8; 16];
        assert_eq!(tx.poll_tx(1_000, &mut tiny), Err(Status::BUFFER_TOO_SMALL));
        // 2 successful transmissions.
        assert!(tx.poll_tx(1_000, &mut frame).unwrap().is_some());
        tx.set_payload(b"NLH1-payload-second").unwrap();
        assert!(tx.poll_tx(2_500, &mut frame).unwrap().is_some());

        let mut rx = UdpBroadcastBeaconRx::new(5_820).with_magic_prefix(*b"NLH1");
        // 1 malformed frame (truncated below Ethernet header length).
        assert!(rx.ingest_ethernet_frame(&[0u8; 8], 2_550).is_none());
        // 1 bad-magic frame.
        let bad_magic_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_820,
            5_820,
            crate::udp_beacon::BeaconTarget::LimitedBroadcast,
            1,
            1,
            b"BAD!-payload",
            &mut frame,
        )
        .unwrap();
        assert!(
            rx.ingest_ethernet_frame(&frame[..bad_magic_len], 2_560)
                .is_none()
        );
        // 2 accepted frames, second from PEER_IP.
        let good1_len = build_udp_beacon_frame(
            OTHER_MAC,
            OTHER_IP,
            5_820,
            5_820,
            crate::udp_beacon::BeaconTarget::LimitedBroadcast,
            1,
            2,
            b"NLH1-first",
            &mut frame,
        )
        .unwrap();
        assert!(
            rx.ingest_ethernet_frame(&frame[..good1_len], 2_600)
                .is_some()
        );
        let good2_len = build_udp_beacon_frame(
            PEER_MAC,
            PEER_IP,
            5_820,
            5_820,
            crate::udp_beacon::BeaconTarget::LimitedBroadcast,
            1,
            3,
            b"NLH1-second-peer",
            &mut frame,
        )
        .unwrap();
        assert!(
            rx.ingest_ethernet_frame(&frame[..good2_len], 2_700)
                .is_some()
        );

        let live = LanBeaconSummarySnapshot::from_endpoints(Some(&tx), Some(&rx), 3_000);
        assert!(live.tx_enabled);
        assert!(live.rx_enabled);
        assert!(live.has_last_peer);
        assert_eq!(live.now_ms, 3_000);
        assert_eq!(live.tx_dst_port, 5_820);
        assert_eq!(live.tx_interval_ms, 1_500);
        assert_eq!(live.tx_frames_sent, 2);
        assert_eq!(live.tx_last_sent_ms, 2_500);
        assert_eq!(live.tx_skipped_or_small, 2);
        assert_eq!(live.tx_last_payload_len, 19);
        assert_eq!(live.rx_dst_port, 5_820);
        assert_eq!(live.rx_frames_accepted, 2);
        assert_eq!(live.rx_bytes_received, 26);
        assert_eq!(live.rx_rejected_magic, 1);
        assert_eq!(live.rx_rejected_malformed, 1);
        assert_eq!(live.rx_last_rx_ms, 2_700);
        assert_eq!(live.rx_last_payload_len, 16);
        assert_eq!(live.rx_last_src_ip, PEER_IP);
        assert_eq!(
            live.flags(),
            LAN_BEACON_SUMMARY_FLAG_TX_ENABLED
                | LAN_BEACON_SUMMARY_FLAG_RX_ENABLED
                | LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER
        );

        assert_eq!(
            encode_lan_beacon_summary(&live, &mut wire),
            Ok(LAN_BEACON_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&wire[0..4], &LAN_BEACON_SUMMARY_MAGIC);
        assert_eq!(wire[4], LAN_BEACON_SUMMARY_VERSION);
        assert_eq!(wire[5], live.flags());
        assert_eq!(&wire[6..8], &5_820u16.to_le_bytes());
        assert_eq!(&wire[8..12], &3_000u32.to_le_bytes());
        assert_eq!(&wire[12..16], &1_500u32.to_le_bytes());
        assert_eq!(&wire[16..20], &2u32.to_le_bytes());
        assert_eq!(&wire[20..24], &2_500u32.to_le_bytes());
        assert_eq!(&wire[24..28], &2u32.to_le_bytes());
        assert_eq!(&wire[28..32], &2u32.to_le_bytes());
        assert_eq!(&wire[32..36], &1u32.to_le_bytes());
        assert_eq!(&wire[36..40], &1u32.to_le_bytes());
        assert_eq!(&wire[40..44], &2_700u32.to_le_bytes());
        assert_eq!(&wire[44..48], &PEER_IP.octets());
        assert_eq!(&wire[48..50], &5_820u16.to_le_bytes());
        assert_eq!(&wire[50..52], &19u16.to_le_bytes());
        assert_eq!(&wire[52..54], &16u16.to_le_bytes());
        assert_eq!(&wire[54..56], &[0u8, 0u8]);
        assert_eq!(&wire[56..60], &26u32.to_le_bytes());
        assert_eq!(decode_lan_beacon_summary(&wire), Ok(live));
    }

    #[test]
    fn lan_beacon_summary_fail_closed_validation() {
        let resign_crc = |buf: &mut [u8; LAN_BEACON_SUMMARY_WIRE_LEN]| {
            let c = crc32c(&buf[..60]);
            buf[60..64].copy_from_slice(&c.to_le_bytes());
        };

        let valid = LanBeaconSummarySnapshot {
            tx_enabled: true,
            rx_enabled: true,
            has_last_peer: true,
            now_ms: 12_345,
            tx_dst_port: 5_820,
            tx_interval_ms: 1_000,
            tx_frames_sent: 10,
            tx_last_sent_ms: 12_000,
            tx_skipped_or_small: 1,
            tx_last_payload_len: 64,
            rx_dst_port: 5_820,
            rx_frames_accepted: 8,
            rx_bytes_received: 512,
            rx_rejected_magic: 2,
            rx_rejected_malformed: 1,
            rx_last_rx_ms: 12_100,
            rx_last_payload_len: 64,
            rx_last_src_ip: PEER_IP,
        };

        let mut wire = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_beacon_summary(&valid, &mut wire),
            Ok(LAN_BEACON_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_beacon_summary(&wire), Ok(valid));

        // Encode buffer too small.
        let mut small = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_beacon_summary(&valid, &mut small),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Encode coherence rejections: disabled TX/RX with non-zero fields.
        let disabled_mutators: [fn(&mut LanBeaconSummarySnapshot); 15] = [
            |s| s.tx_dst_port = 5_820,
            |s| s.tx_interval_ms = 1_000,
            |s| s.tx_frames_sent = 1,
            |s| s.tx_last_sent_ms = 100,
            |s| s.tx_skipped_or_small = 1,
            |s| s.tx_last_payload_len = 64,
            |s| s.has_last_peer = true,
            |s| s.rx_dst_port = 5_820,
            |s| s.rx_frames_accepted = 1,
            |s| s.rx_bytes_received = 64,
            |s| s.rx_rejected_magic = 1,
            |s| s.rx_rejected_malformed = 1,
            |s| s.rx_last_rx_ms = 100,
            |s| s.rx_last_payload_len = 64,
            |s| s.rx_last_src_ip = PEER_IP,
        ];
        for mutate in disabled_mutators {
            let mut m = LanBeaconSummarySnapshot::zero();
            mutate(&mut m);
            assert_eq!(
                encode_lan_beacon_summary(&m, &mut wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Encode coherence rejections: last-peer invariants with rx_enabled = true.
        let mut bad = valid;
        bad.rx_frames_accepted = 0;
        assert_eq!(
            encode_lan_beacon_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.rx_last_src_ip = Ipv4Addr::UNSPECIFIED;
        assert_eq!(
            encode_lan_beacon_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad = valid;
        bad.has_last_peer = false;
        assert_eq!(
            encode_lan_beacon_summary(&bad, &mut wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Re-encode valid payload for decode mutation checks.
        encode_lan_beacon_summary(&valid, &mut wire).unwrap();

        // Decode length checks.
        assert_eq!(
            decode_lan_beacon_summary(&wire[..LAN_BEACON_SUMMARY_WIRE_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let mut oversized = [0u8; LAN_BEACON_SUMMARY_WIRE_LEN + 1];
        oversized[..LAN_BEACON_SUMMARY_WIRE_LEN].copy_from_slice(&wire);
        assert_eq!(
            decode_lan_beacon_summary(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad magic.
        let mut bad_wire = wire;
        bad_wire[0] = b'X';
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version.
        let mut bad_wire = wire;
        bad_wire[4] = 2;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // Unknown flag bits (bits 3..=7).
        for bit in 3..8 {
            let mut bad_wire = wire;
            bad_wire[5] |= 1 << bit;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_beacon_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero reserved bytes [54..56].
        for idx in [54usize, 55usize] {
            let mut bad_wire = wire;
            bad_wire[idx] = 1;
            resign_crc(&mut bad_wire);
            assert_eq!(
                decode_lan_beacon_summary(&bad_wire),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Wire flag/field incoherence with valid CRC.
        // 1. TX disabled with non-zero TX fields.
        let mut bad_wire = wire;
        bad_wire[5] &= !LAN_BEACON_SUMMARY_FLAG_TX_ENABLED;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // 2. RX disabled with non-zero RX fields.
        let mut bad_wire = wire;
        bad_wire[5] &=
            !(LAN_BEACON_SUMMARY_FLAG_RX_ENABLED | LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER);
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // 3. HAS_LAST_PEER set with zero IP.
        let mut bad_wire = wire;
        bad_wire[44..48].fill(0);
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // 4. HAS_LAST_PEER set with rx_frames_accepted == 0.
        let mut bad_wire = wire;
        bad_wire[28..32].fill(0);
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // 5. HAS_LAST_PEER clear with non-zero IP.
        let mut bad_wire = wire;
        bad_wire[5] &= !LAN_BEACON_SUMMARY_FLAG_HAS_LAST_PEER;
        resign_crc(&mut bad_wire);
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );

        // CRC-32C mismatch.
        let mut bad_wire = wire;
        bad_wire[63] ^= 0x01;
        assert_eq!(
            decode_lan_beacon_summary(&bad_wire),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn udp_diag_beac_unicast_broadcast_fallback_and_all_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let mut snap = sample_health();
        snap.active_subsystems |= LAN_SUBSYSTEM_BEACON_TX | LAN_SUBSYSTEM_BEACON_RX;
        snap.beacon_tx_frames = 14;
        snap.beacon_rx_accepted = 9;

        let explicit_beac = LanBeaconSummarySnapshot {
            tx_enabled: true,
            rx_enabled: true,
            has_last_peer: true,
            now_ms: 44_444,
            tx_dst_port: 5_820,
            tx_interval_ms: 1_000,
            tx_frames_sent: 14,
            tx_last_sent_ms: 44_000,
            tx_skipped_or_small: 2,
            tx_last_payload_len: 64,
            rx_dst_port: 5_820,
            rx_frames_accepted: 9,
            rx_bytes_received: 576,
            rx_rejected_magic: 3,
            rx_rejected_malformed: 1,
            rx_last_rx_ms: 44_200,
            rx_last_payload_len: 64,
            rx_last_src_ip: PEER_IP,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast BEAC with explicit UdpDiagContext -> BeacReply(106).
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            48_501,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_BEAC,
            &mut req,
        );
        assert!(resp.is_candidate_frame(&req[..unicast_len]));
        let ctx_explicit = UdpDiagContext::new(&snap).with_beacon(&explicit_beac);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                44_444,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_BEAC_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.src_mac, LOCAL_MAC);
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.src_ip, LOCAL_IP);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.ipv4.identification, 0);
        assert_eq!(parsed.udp.src_port, DEFAULT_UDP_DIAG_PORT);
        assert_eq!(parsed.udp.dst_port, 48_501);
        assert_eq!(parsed.payload.len(), LAN_BEACON_SUMMARY_WIRE_LEN);
        assert_eq!(&parsed.payload[..4], &LAN_BEACON_SUMMARY_MAGIC);
        assert_eq!(
            decode_lan_beacon_summary(parsed.payload).unwrap(),
            explicit_beac
        );

        // 2. Broadcast BEAC with beacon = None -> coherent fallback from health.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            48_502,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_BEAC,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_BEAC_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_fb.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed_fb.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed_fb.ipv4.identification, 1);
        let decoded_fb = decode_lan_beacon_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.tx_enabled);
        assert!(decoded_fb.rx_enabled);
        assert!(!decoded_fb.has_last_peer);
        assert_eq!(decoded_fb.now_ms, 55_555);
        assert_eq!(decoded_fb.tx_frames_sent, 14);
        assert_eq!(decoded_fb.rx_frames_accepted, 9);
        assert_eq!(decoded_fb.rx_last_src_ip, Ipv4Addr::UNSPECIFIED);

        // 3. Fallback via backwards-compatible handle_ethernet_frame when beacon TX/RX are off.
        let mut off_snap = snap;
        off_snap.active_subsystems &= !(LAN_SUBSYSTEM_BEACON_TX | LAN_SUBSYSTEM_BEACON_RX);
        let ev_compat = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &off_snap,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_compat,
            UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN)
        );
        let decoded_off = decode_lan_beacon_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_BEAC_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert!(!decoded_off.tx_enabled);
        assert!(!decoded_off.rx_enabled);
        assert!(!decoded_off.has_last_peer);
        assert_eq!(decoded_off.tx_frames_sent, 0);
        assert_eq!(decoded_off.rx_frames_accepted, 0);
        assert_eq!(decoded_off.now_ms, off_snap.captured_ms as u32);

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing beac_replies_sent.
        let mut small = [0u8; UDP_DIAG_BEAC_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                60_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().beac_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 11 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let arp = LanArpSummarySnapshot::zero();
        let igmp = LanIgmpSummarySnapshot::zero();
        let secu = LanSecuSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&arp)
            .with_igmp(&igmp)
            .with_secu(&secu)
            .with_beacon(&explicit_beac);
        for (port_off, cmd, expected_ev) in [
            (
                60u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                61u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                62u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                63u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                64u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                65u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                66u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                67u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
            (
                68u16,
                UDP_DIAG_CMD_IGMP,
                UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN),
            ),
            (
                69u16,
                UDP_DIAG_CMD_SECU,
                UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN),
            ),
            (
                70u16,
                UDP_DIAG_CMD_BEAC,
                UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                48_500 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    61_000,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_BEAC_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 13);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 1);
        assert_eq!(resp.stats().igmp_replies_sent, 1);
        assert_eq!(resp.stats().secu_replies_sent, 1);
        assert_eq!(resp.stats().beac_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 14);
    }

    #[test]
    fn dhcp_enum_codes_and_nld1_roundtrip_across_modes() {
        assert_eq!(UDP_DIAG_CMD_DHCP, *b"DHCP");
        assert_eq!(LAN_DHCP_SUMMARY_MAGIC, *b"NLD1");
        assert_eq!(LAN_DHCP_SUMMARY_VERSION, 1);
        assert_eq!(LAN_DHCP_SUMMARY_WIRE_LEN, 64);
        assert_eq!(UDP_DIAG_DHCP_REPLY_FRAME_LEN, 106);

        for (code, expected) in [
            (0u8, LanIpModeCode::LinkDown),
            (1, LanIpModeCode::Static),
            (2, LanIpModeCode::DhcpDiscovering),
            (3, LanIpModeCode::DhcpBound),
            (4, LanIpModeCode::LinkLocalProbing),
            (5, LanIpModeCode::LinkLocalActive),
        ] {
            assert_eq!(LanIpModeCode::from_u8(code), Some(expected));
            assert_eq!(expected.to_u8(), code);
        }
        assert_eq!(LanIpModeCode::from_u8(6), None);
        assert_eq!(LanIpModeCode::from_u8(255), None);

        for (code, expected) in [
            (0u8, DhcpClientStateCode::Init),
            (1, DhcpClientStateCode::Selecting),
            (2, DhcpClientStateCode::Requesting),
            (3, DhcpClientStateCode::Bound),
            (4, DhcpClientStateCode::Renewing),
            (5, DhcpClientStateCode::Rebinding),
            (6, DhcpClientStateCode::ExpiredFallback),
        ] {
            assert_eq!(DhcpClientStateCode::from_u8(code), Some(expected));
            assert_eq!(expected.to_u8(), code);
        }
        assert_eq!(DhcpClientStateCode::from_u8(7), None);
        assert_eq!(DhcpClientStateCode::from_u8(255), None);

        let sample_lease = Dhcpv4Lease {
            assigned_ip: Ipv4Addr::new(192, 168, 50, 42),
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(1, 1, 1, 1)),
            lease_secs: 3_600,
            obtained_ms: 1_000,
            t1_renew_ms: 1_801_000,
            t2_rebind_ms: 3_151_000,
            expires_ms: 3_601_000,
        };
        assert_eq!(
            LanIpModeCode::from_auto_ip_mode(AutoIpMode::LinkDown),
            LanIpModeCode::LinkDown
        );
        assert_eq!(
            LanIpModeCode::from_auto_ip_mode(AutoIpMode::DhcpDiscovering),
            LanIpModeCode::DhcpDiscovering
        );
        assert_eq!(
            LanIpModeCode::from_auto_ip_mode(AutoIpMode::DhcpBound(sample_lease)),
            LanIpModeCode::DhcpBound
        );
        assert_eq!(
            LanIpModeCode::from_auto_ip_mode(AutoIpMode::LinkLocalProbing),
            LanIpModeCode::LinkLocalProbing
        );
        assert_eq!(
            LanIpModeCode::from_auto_ip_mode(AutoIpMode::LinkLocalActive(Ipv4Addr::new(
                169, 254, 12, 34
            ))),
            LanIpModeCode::LinkLocalActive
        );

        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Init),
            DhcpClientStateCode::Init
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Selecting { attempts: 1 }),
            DhcpClientStateCode::Selecting
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Requesting {
                offered_ip: LOCAL_IP,
                server_ip: Ipv4Addr::new(192, 168, 50, 1),
                attempts: 1,
            }),
            DhcpClientStateCode::Requesting
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Bound(sample_lease)),
            DhcpClientStateCode::Bound
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Renewing {
                lease: sample_lease,
                attempts: 1,
            }),
            DhcpClientStateCode::Renewing
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::Rebinding {
                lease: sample_lease,
                attempts: 1,
            }),
            DhcpClientStateCode::Rebinding
        );
        assert_eq!(
            DhcpClientStateCode::from_client_state(Dhcpv4ClientState::ExpiredFallback),
            DhcpClientStateCode::ExpiredFallback
        );

        // 1. LinkDown (zero/default)
        let mut buf = [0xAAu8; LAN_DHCP_SUMMARY_WIRE_LEN];
        let down = LanDhcpSummarySnapshot::zero();
        assert_eq!(down, LanDhcpSummarySnapshot::default());
        assert_eq!(down.flags(), 0);
        assert_eq!(
            encode_lan_dhcp_summary(&down, &mut buf),
            Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&buf[0..4], &LAN_DHCP_SUMMARY_MAGIC);
        assert_eq!(buf[4], LAN_DHCP_SUMMARY_VERSION);
        assert_eq!(buf[5], 0);
        assert_eq!(&buf[56..60], &[0u8; 4]);
        assert_eq!(decode_lan_dhcp_summary(&buf), Ok(down));

        // 2. Static
        let static_snap = LanDhcpSummarySnapshot {
            link_up: true,
            ip_mode: LanIpModeCode::Static,
            dhcp_state: DhcpClientStateCode::Init,
            now_ms: 10_500,
            active_ip: Some(Ipv4Addr::new(10, 42, 7, 1)),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 252),
            gateway: Some(Ipv4Addr::new(10, 42, 7, 2)),
            dns: Some(Ipv4Addr::new(8, 8, 8, 8)),
            server_ip: Ipv4Addr::UNSPECIFIED,
            lease_secs: 0,
            lease_remaining_secs: 0,
            leases_obtained: 0,
            renew_attempts: 0,
            rebind_attempts: 0,
            fallback_count: 0,
        };
        assert_eq!(
            static_snap.flags(),
            LAN_DHCP_SUMMARY_FLAG_LINK_UP
                | LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP
                | LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY
                | LAN_DHCP_SUMMARY_FLAG_HAS_DNS
        );
        assert_eq!(
            encode_lan_dhcp_summary(&static_snap, &mut buf),
            Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_dhcp_summary(&buf), Ok(static_snap));

        // 3. DhcpBound with lease, gateway, DNS, server_ip, and counters
        let bound_snap = LanDhcpSummarySnapshot {
            link_up: true,
            ip_mode: LanIpModeCode::DhcpBound,
            dhcp_state: DhcpClientStateCode::Renewing,
            now_ms: 1_850_000,
            active_ip: Some(Ipv4Addr::new(192, 168, 50, 42)),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 50, 2)),
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            lease_secs: 3_600,
            lease_remaining_secs: 1_751,
            leases_obtained: 4,
            renew_attempts: 7,
            rebind_attempts: 2,
            fallback_count: 1,
        };
        assert_eq!(
            bound_snap.flags(),
            LAN_DHCP_SUMMARY_FLAG_LINK_UP
                | LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP
                | LAN_DHCP_SUMMARY_FLAG_HAS_GATEWAY
                | LAN_DHCP_SUMMARY_FLAG_HAS_DNS
                | LAN_DHCP_SUMMARY_FLAG_HAS_LEASE
        );
        assert_eq!(
            encode_lan_dhcp_summary(&bound_snap, &mut buf),
            Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_dhcp_summary(&buf), Ok(bound_snap));

        // 4. LinkLocalActive
        let ll_snap = LanDhcpSummarySnapshot {
            link_up: true,
            ip_mode: LanIpModeCode::LinkLocalActive,
            dhcp_state: DhcpClientStateCode::ExpiredFallback,
            now_ms: 42_000,
            active_ip: Some(Ipv4Addr::new(169, 254, 12, 34)),
            subnet_mask: Ipv4Addr::new(255, 255, 0, 0),
            gateway: None,
            dns: None,
            server_ip: Ipv4Addr::UNSPECIFIED,
            lease_secs: 0,
            lease_remaining_secs: 0,
            leases_obtained: 0,
            renew_attempts: 0,
            rebind_attempts: 0,
            fallback_count: 2,
        };
        assert_eq!(
            ll_snap.flags(),
            LAN_DHCP_SUMMARY_FLAG_LINK_UP | LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP
        );
        assert_eq!(
            encode_lan_dhcp_summary(&ll_snap, &mut buf),
            Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
        );
        assert_eq!(decode_lan_dhcp_summary(&buf), Ok(ll_snap));
    }

    #[test]
    fn nld1_fail_closed_validation_on_encode_and_decode() {
        let valid_bound = LanDhcpSummarySnapshot {
            link_up: true,
            ip_mode: LanIpModeCode::DhcpBound,
            dhcp_state: DhcpClientStateCode::Bound,
            now_ms: 5_000,
            active_ip: Some(Ipv4Addr::new(192, 168, 50, 42)),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(1, 1, 1, 1)),
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            lease_secs: 3_600,
            lease_remaining_secs: 3_596,
            leases_obtained: 1,
            renew_attempts: 0,
            rebind_attempts: 0,
            fallback_count: 0,
        };

        // Short buffers -> BUFFER_TOO_SMALL.
        let mut short_out = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_dhcp_summary(&valid_bound, &mut short_out),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            decode_lan_dhcp_summary(&short_out),
            Err(Status::BUFFER_TOO_SMALL)
        );

        let mut base = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_dhcp_summary(&valid_bound, &mut base),
            Ok(LAN_DHCP_SUMMARY_WIRE_LEN)
        );

        // Trailing bytes -> INVALID_ARGUMENT.
        let mut trailing = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN + 1];
        trailing[..LAN_DHCP_SUMMARY_WIRE_LEN].copy_from_slice(&base);
        assert_eq!(
            decode_lan_dhcp_summary(&trailing),
            Err(Status::INVALID_ARGUMENT)
        );

        // Encode-side coherence rejections.
        let mut bad_out = [0u8; LAN_DHCP_SUMMARY_WIRE_LEN];
        let invalid_snapshots = [
            // Unspecified active_ip / gateway / dns inside Some(_)
            LanDhcpSummarySnapshot {
                active_ip: Some(Ipv4Addr::UNSPECIFIED),
                ..valid_bound
            },
            LanDhcpSummarySnapshot {
                gateway: Some(Ipv4Addr::UNSPECIFIED),
                ..valid_bound
            },
            LanDhcpSummarySnapshot {
                dns: Some(Ipv4Addr::UNSPECIFIED),
                ..valid_bound
            },
            // !link_up with non-LinkDown mode or active IP
            LanDhcpSummarySnapshot {
                link_up: false,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                ..LanDhcpSummarySnapshot::zero()
            },
            LanDhcpSummarySnapshot {
                link_up: false,
                ip_mode: LanIpModeCode::LinkDown,
                active_ip: Some(LOCAL_IP),
                ..LanDhcpSummarySnapshot::zero()
            },
            // active_ip == None with subnet_mask, gateway, dns, server_ip, or lease_secs
            LanDhcpSummarySnapshot {
                link_up: true,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
                ..LanDhcpSummarySnapshot::zero()
            },
            LanDhcpSummarySnapshot {
                link_up: true,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
                ..LanDhcpSummarySnapshot::zero()
            },
            LanDhcpSummarySnapshot {
                link_up: true,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                dns: Some(Ipv4Addr::new(1, 1, 1, 1)),
                ..LanDhcpSummarySnapshot::zero()
            },
            LanDhcpSummarySnapshot {
                link_up: true,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                server_ip: Ipv4Addr::new(192, 168, 50, 1),
                ..LanDhcpSummarySnapshot::zero()
            },
            LanDhcpSummarySnapshot {
                link_up: true,
                ip_mode: LanIpModeCode::DhcpBound,
                lease_secs: 60,
                ..LanDhcpSummarySnapshot::zero()
            },
            // lease_secs == 0 with non-zero remaining or non-zero server_ip
            LanDhcpSummarySnapshot {
                lease_secs: 0,
                lease_remaining_secs: 1,
                server_ip: Ipv4Addr::UNSPECIFIED,
                ..valid_bound
            },
            LanDhcpSummarySnapshot {
                lease_secs: 0,
                lease_remaining_secs: 0,
                server_ip: Ipv4Addr::new(192, 168, 50, 1),
                ..valid_bound
            },
            // lease_remaining_secs > lease_secs
            LanDhcpSummarySnapshot {
                lease_secs: 600,
                lease_remaining_secs: 601,
                ..valid_bound
            },
            // HAS_LEASE with non-DhcpBound mode
            LanDhcpSummarySnapshot {
                ip_mode: LanIpModeCode::Static,
                ..valid_bound
            },
            LanDhcpSummarySnapshot {
                ip_mode: LanIpModeCode::LinkLocalActive,
                ..valid_bound
            },
            // Non-contiguous CIDR subnet mask
            LanDhcpSummarySnapshot {
                subnet_mask: Ipv4Addr::new(255, 0, 255, 0),
                ..valid_bound
            },
            LanDhcpSummarySnapshot {
                subnet_mask: Ipv4Addr::new(0, 255, 255, 255),
                ..valid_bound
            },
        ];
        for bad in invalid_snapshots {
            assert_eq!(
                encode_lan_dhcp_summary(&bad, &mut bad_out),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Helper to resign CRC-32C after tampering header/body bytes.
        let resign = |mut frame: [u8; LAN_DHCP_SUMMARY_WIRE_LEN]| {
            let crc = crc32c(&frame[..60]);
            frame[60..64].copy_from_slice(&crc.to_le_bytes());
            frame
        };

        // Bad magic, bad version, unknown flags, bad ip_mode, bad dhcp_state, non-zero reserved,
        // bad CRC.
        let mut bad_magic = base;
        bad_magic[0] = b'X';
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_magic)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_ver = base;
        bad_ver[4] = 2;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_ver)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_flags = base;
        bad_flags[5] |= 1 << 5;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_flags)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_mode = base;
        bad_mode[6] = 6;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_mode)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_state = base;
        bad_state[7] = 7;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_state)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_reserved = base;
        bad_reserved[59] = 1;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_reserved)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_crc = base;
        bad_crc[60] ^= 0x01;
        assert_eq!(
            decode_lan_dhcp_summary(&bad_crc),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wire flag-vs-field coherence mismatches (resigned with valid CRC).
        let mut flag_clear_nonzero_ip = base;
        flag_clear_nonzero_ip[5] &= !LAN_DHCP_SUMMARY_FLAG_HAS_ACTIVE_IP;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(flag_clear_nonzero_ip)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut flag_set_zero_gw = base;
        flag_set_zero_gw[20..24].copy_from_slice(&[0; 4]);
        assert_eq!(
            decode_lan_dhcp_summary(&resign(flag_set_zero_gw)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut flag_clear_nonzero_dns = base;
        flag_clear_nonzero_dns[5] &= !LAN_DHCP_SUMMARY_FLAG_HAS_DNS;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(flag_clear_nonzero_dns)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut flag_clear_nonzero_lease = base;
        flag_clear_nonzero_lease[5] &= !LAN_DHCP_SUMMARY_FLAG_HAS_LEASE;
        assert_eq!(
            decode_lan_dhcp_summary(&resign(flag_clear_nonzero_lease)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut flag_set_zero_lease = base;
        flag_set_zero_lease[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            decode_lan_dhcp_summary(&resign(flag_set_zero_lease)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_cidr_wire = base;
        bad_cidr_wire[16..20].copy_from_slice(&[255, 0, 255, 0]);
        assert_eq!(
            decode_lan_dhcp_summary(&resign(bad_cidr_wire)),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn dhcp_command_unicast_broadcast_fallback_and_all_twelve_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let explicit_dhcp = LanDhcpSummarySnapshot {
            link_up: true,
            ip_mode: LanIpModeCode::DhcpBound,
            dhcp_state: DhcpClientStateCode::Bound,
            now_ms: 50_000,
            active_ip: Some(LOCAL_IP),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 50, 2)),
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            lease_secs: 3_600,
            lease_remaining_secs: 3_551,
            leases_obtained: 2,
            renew_attempts: 1,
            rebind_attempts: 0,
            fallback_count: 0,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast DHCP with explicit context.
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            49_100,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_DHCP,
            &mut req,
        );
        let ctx_explicit = UdpDiagContext::new(&snap).with_dhcp(&explicit_dhcp);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                50_000,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_DHCP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.udp.dst_port, 49_100);
        assert_eq!(decode_lan_dhcp_summary(parsed.payload), Ok(explicit_dhcp));

        // 2. Broadcast DHCP with fallback (ctx.dhcp == None) for DhcpBound health snapshot.
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            49_101,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_DHCP,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN));
        let parsed_fb = parse_eth_ipv4_udp(&out[..UDP_DIAG_DHCP_REPLY_FRAME_LEN]).unwrap();
        let decoded_fb = decode_lan_dhcp_summary(parsed_fb.payload).unwrap();
        assert!(decoded_fb.link_up);
        assert_eq!(decoded_fb.ip_mode, LanIpModeCode::DhcpBound);
        assert_eq!(decoded_fb.dhcp_state, DhcpClientStateCode::Bound);
        assert_eq!(decoded_fb.now_ms, 55_555);
        assert_eq!(decoded_fb.active_ip, Some(LOCAL_IP));
        assert_eq!(decoded_fb.subnet_mask, Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(decoded_fb.gateway, None);
        assert_eq!(decoded_fb.dns, None);
        assert_eq!(decoded_fb.server_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(decoded_fb.lease_secs, 0);
        assert_eq!(decoded_fb.lease_remaining_secs, 0);

        // 3. Fallback for LinkLocalActive health snapshot -> 255.255.0.0 subnet mask.
        let ll_ip = Ipv4Addr::new(169, 254, 44, 55);
        let mut ll_health = snap;
        ll_health.active_ip = Some(ll_ip);
        ll_health.auto_ip_mode = AutoIpMode::LinkLocalActive(ll_ip);
        let ev_ll = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &ll_health,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_ll,
            UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
        );
        let decoded_ll = decode_lan_dhcp_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_DHCP_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert!(decoded_ll.link_up);
        assert_eq!(decoded_ll.ip_mode, LanIpModeCode::LinkLocalActive);
        assert_eq!(decoded_ll.dhcp_state, DhcpClientStateCode::ExpiredFallback);
        assert_eq!(decoded_ll.active_ip, Some(ll_ip));
        assert_eq!(decoded_ll.subnet_mask, Ipv4Addr::new(255, 255, 0, 0));
        assert_eq!(decoded_ll.lease_secs, 0);

        // 4. Fallback for LinkDown health snapshot -> all zeroed except now_ms.
        let down_health = LanHealthSnapshot::zero();
        let ev_down = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &down_health,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_down,
            UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN)
        );
        let decoded_down = decode_lan_dhcp_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_DHCP_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert_eq!(decoded_down, LanDhcpSummarySnapshot::zero());

        // 5. BUFFER_TOO_SMALL increments buffer_too_small without advancing dhcp_replies_sent.
        let mut small = [0u8; UDP_DIAG_DHCP_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                60_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().dhcp_replies_sent, 4);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 6. All 12 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let arp = LanArpSummarySnapshot::zero();
        let igmp = LanIgmpSummarySnapshot::zero();
        let secu = LanSecuSummarySnapshot::zero();
        let beacon = LanBeaconSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&arp)
            .with_igmp(&igmp)
            .with_secu(&secu)
            .with_beacon(&beacon)
            .with_dhcp(&explicit_dhcp);
        for (port_off, cmd, expected_ev) in [
            (
                80u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                81u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                82u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                83u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                84u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                85u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                86u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                87u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
            (
                88u16,
                UDP_DIAG_CMD_IGMP,
                UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN),
            ),
            (
                89u16,
                UDP_DIAG_CMD_SECU,
                UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN),
            ),
            (
                90u16,
                UDP_DIAG_CMD_BEAC,
                UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN),
            ),
            (
                91u16,
                UDP_DIAG_CMD_DHCP,
                UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                49_500 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    62_000,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_DHCP_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 15);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 1);
        assert_eq!(resp.stats().igmp_replies_sent, 1);
        assert_eq!(resp.stats().secu_replies_sent, 1);
        assert_eq!(resp.stats().beac_replies_sent, 1);
        assert_eq!(resp.stats().dhcp_replies_sent, 5);
        assert_eq!(resp.stats().total_replies_sent(), 16);
    }

    #[test]
    fn lan_full_summary_round_trip_zero_healthy_degraded_and_conflicted() {
        assert_eq!(LAN_FULL_SUMMARY_WIRE_LEN, 64);
        assert_eq!(UDP_DIAG_SUMM_REPLY_FRAME_LEN, 106);

        // 1. Zero / Default / LinkDown snapshot round-trip.
        let zero = LanFullSummarySnapshot::zero();
        assert_eq!(zero, LanFullSummarySnapshot::default());
        assert_eq!(zero.verdict, LanHealthVerdict::Faulted);
        assert_eq!(zero.ip_mode, LanIpModeCode::LinkDown);
        assert_eq!(zero.flags(), 0);

        let mut buf = [0xAAu8; LAN_FULL_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_full_summary(&zero, &mut buf),
            Ok(LAN_FULL_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&buf[0..4], &LAN_FULL_SUMMARY_MAGIC);
        assert_eq!(buf[4], LAN_FULL_SUMMARY_VERSION);
        assert_eq!(buf[5], 2); // Faulted
        assert_eq!(buf[6], 0); // LinkDown
        assert_eq!(buf[7], 0); // flags
        assert_eq!(decode_lan_full_summary(&buf), Ok(zero));

        // 2. Healthy full-stack snapshot round-trip verifying every wire offset.
        let all_health = LAN_FULL_HEALTH_LINK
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
        let healthy = LanFullSummarySnapshot {
            verdict: LanHealthVerdict::Ready,
            ip_mode: LanIpModeCode::DhcpBound,
            link_up: true,
            shutting_down: false,
            ptp_locked: true,
            acd_conflicted: false,
            now_ms: 0x1122_3344,
            active_ip: Some(Ipv4Addr::new(192, 168, 50, 10)),
            subsystem_health_mask: all_health,
            active_subsystems: 0x0000_FFFF,
            uptime_secs: 86_400,
            total_diag_replies_sent: 123,
            rx_error_or_drop_count: 4,
            tx_drop_or_error_count: 2,
            arp_neighbors: 7,
            mdns_peers: 3,
            health_peers_active: 5,
            igmp_groups: 2,
            lldp_neighbors: 1,
            link_flaps: 6,
            acl_denied: 3,
            malformed_frames: 1,
        };
        assert_eq!(
            healthy.flags(),
            LAN_FULL_SUMMARY_FLAG_LINK_UP
                | LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP
                | LAN_FULL_SUMMARY_FLAG_PTP_LOCKED
        );
        assert_eq!(
            encode_lan_full_summary(&healthy, &mut buf),
            Ok(LAN_FULL_SUMMARY_WIRE_LEN)
        );
        assert_eq!(&buf[0..4], b"NLSU");
        assert_eq!(buf[4], 1);
        assert_eq!(buf[5], 0); // Ready
        assert_eq!(buf[6], 3); // DhcpBound
        assert_eq!(buf[7], healthy.flags());
        assert_eq!(&buf[8..12], &0x1122_3344u32.to_le_bytes());
        assert_eq!(&buf[12..16], &[192, 168, 50, 10]);
        assert_eq!(&buf[16..20], &all_health.to_le_bytes());
        assert_eq!(&buf[20..24], &0x0000_FFFFu32.to_le_bytes());
        assert_eq!(&buf[24..28], &86_400u32.to_le_bytes());
        assert_eq!(&buf[28..32], &123u32.to_le_bytes());
        assert_eq!(&buf[32..36], &4u32.to_le_bytes());
        assert_eq!(&buf[36..40], &2u32.to_le_bytes());
        assert_eq!(&buf[40..42], &7u16.to_le_bytes());
        assert_eq!(&buf[42..44], &3u16.to_le_bytes());
        assert_eq!(&buf[44..46], &5u16.to_le_bytes());
        assert_eq!(&buf[46..48], &2u16.to_le_bytes());
        assert_eq!(&buf[48..50], &1u16.to_le_bytes());
        assert_eq!(&buf[50..52], &6u16.to_le_bytes());
        assert_eq!(&buf[52..56], &3u32.to_le_bytes());
        assert_eq!(&buf[56..60], &1u32.to_le_bytes());
        assert_eq!(&buf[60..64], &crc32c(&buf[..60]).to_le_bytes());
        assert_eq!(decode_lan_full_summary(&buf), Ok(healthy));

        // 3. Degraded / ACD-conflicted / shutting-down snapshot round-trip.
        let conflicted = LanFullSummarySnapshot {
            verdict: LanHealthVerdict::Degraded,
            ip_mode: LanIpModeCode::LinkLocalActive,
            link_up: true,
            shutting_down: true,
            ptp_locked: false,
            acd_conflicted: true,
            now_ms: 99_000,
            active_ip: Some(Ipv4Addr::new(169, 254, 12, 34)),
            subsystem_health_mask: LAN_FULL_HEALTH_LINK | LAN_FULL_HEALTH_DHCP,
            active_subsystems: u32::from(LAN_SUBSYSTEM_ACD | LAN_SUBSYSTEM_ACL),
            uptime_secs: 99,
            total_diag_replies_sent: 10,
            rx_error_or_drop_count: 9,
            tx_drop_or_error_count: 3,
            arp_neighbors: 1,
            mdns_peers: 0,
            health_peers_active: 0,
            igmp_groups: 0,
            lldp_neighbors: 0,
            link_flaps: 2,
            acl_denied: 5,
            malformed_frames: 4,
        };
        assert_eq!(
            conflicted.flags(),
            LAN_FULL_SUMMARY_FLAG_LINK_UP
                | LAN_FULL_SUMMARY_FLAG_SHUTTING_DOWN
                | LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP
                | LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED
        );
        assert_eq!(
            encode_lan_full_summary(&conflicted, &mut buf),
            Ok(LAN_FULL_SUMMARY_WIRE_LEN)
        );
        assert_eq!(buf[5], 1); // Degraded
        assert_eq!(decode_lan_full_summary(&buf), Ok(conflicted));

        // 4. from_health derivation and large 64-bit ms_to_secs_u32 conversion.
        assert_eq!(
            LanFullSummarySnapshot::from_health(&LanHealthSnapshot::zero(), 0, 0, 0),
            LanFullSummarySnapshot::zero()
        );
        let big_ms = 5_000_000_000u64; // > u32::MAX
        assert_eq!(div_u64_by_u16(big_ms, 1_000), 5_000_000);
        assert_eq!(ms_to_secs_u32(big_ms), 5_000_000);
        assert_eq!(ms_to_secs_u32(u64::MAX), u32::MAX);
    }

    #[test]
    fn lan_full_summary_fail_closed_validation() {
        let valid = LanFullSummarySnapshot {
            verdict: LanHealthVerdict::Ready,
            ip_mode: LanIpModeCode::DhcpBound,
            link_up: true,
            shutting_down: false,
            ptp_locked: true,
            acd_conflicted: false,
            now_ms: 42_000,
            active_ip: Some(LOCAL_IP),
            subsystem_health_mask: LAN_FULL_HEALTH_LINK
                | LAN_FULL_HEALTH_DHCP
                | LAN_FULL_HEALTH_ARP
                | LAN_FULL_HEALTH_SECURITY
                | LAN_FULL_HEALTH_UDP_DIAG,
            active_subsystems: u32::from(LAN_SUBSYSTEM_UDP_DIAG),
            uptime_secs: 42,
            total_diag_replies_sent: 7,
            rx_error_or_drop_count: 0,
            tx_drop_or_error_count: 0,
            arp_neighbors: 2,
            mdns_peers: 1,
            health_peers_active: 1,
            igmp_groups: 0,
            lldp_neighbors: 1,
            link_flaps: 1,
            acl_denied: 0,
            malformed_frames: 0,
        };

        // Short encode/decode buffer -> BUFFER_TOO_SMALL; trailing byte -> INVALID_ARGUMENT.
        let mut short_out = [0u8; LAN_FULL_SUMMARY_WIRE_LEN - 1];
        assert_eq!(
            encode_lan_full_summary(&valid, &mut short_out),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            decode_lan_full_summary(&short_out),
            Err(Status::BUFFER_TOO_SMALL)
        );

        let mut base = [0u8; LAN_FULL_SUMMARY_WIRE_LEN];
        assert_eq!(
            encode_lan_full_summary(&valid, &mut base),
            Ok(LAN_FULL_SUMMARY_WIRE_LEN)
        );
        let mut long_buf = [0u8; LAN_FULL_SUMMARY_WIRE_LEN + 1];
        long_buf[..LAN_FULL_SUMMARY_WIRE_LEN].copy_from_slice(&base);
        assert_eq!(
            decode_lan_full_summary(&long_buf),
            Err(Status::INVALID_ARGUMENT)
        );

        // Invalid snapshots rejected fail-closed on encode.
        let invalid_snapshots = [
            // Unknown subsystem_health_mask bits (11..31)
            LanFullSummarySnapshot {
                subsystem_health_mask: valid.subsystem_health_mask | (1 << 11),
                ..valid
            },
            LanFullSummarySnapshot {
                subsystem_health_mask: valid.subsystem_health_mask | (1 << 31),
                ..valid
            },
            // Unspecified active_ip
            LanFullSummarySnapshot {
                active_ip: Some(Ipv4Addr::UNSPECIFIED),
                ..valid
            },
            // !link_up with non-LinkDown ip_mode
            LanFullSummarySnapshot {
                link_up: false,
                ip_mode: LanIpModeCode::DhcpDiscovering,
                active_ip: None,
                subsystem_health_mask: 0,
                ..LanFullSummarySnapshot::zero()
            },
            // !link_up with active_ip set
            LanFullSummarySnapshot {
                link_up: false,
                ip_mode: LanIpModeCode::LinkDown,
                active_ip: Some(LOCAL_IP),
                subsystem_health_mask: 0,
                ..LanFullSummarySnapshot::zero()
            },
            // !link_up with LAN_FULL_HEALTH_LINK set
            LanFullSummarySnapshot {
                link_up: false,
                ip_mode: LanIpModeCode::LinkDown,
                active_ip: None,
                subsystem_health_mask: LAN_FULL_HEALTH_LINK,
                ..LanFullSummarySnapshot::zero()
            },
            // link_up with LAN_FULL_HEALTH_LINK clear
            LanFullSummarySnapshot {
                subsystem_health_mask: valid.subsystem_health_mask & !LAN_FULL_HEALTH_LINK,
                ..valid
            },
            // acd_conflicted with LAN_FULL_HEALTH_SECURITY set
            LanFullSummarySnapshot {
                acd_conflicted: true,
                subsystem_health_mask: valid.subsystem_health_mask | LAN_FULL_HEALTH_SECURITY,
                ..valid
            },
        ];
        let mut tmp_out = [0u8; LAN_FULL_SUMMARY_WIRE_LEN];
        for bad in invalid_snapshots {
            assert_eq!(
                encode_lan_full_summary(&bad, &mut tmp_out),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let resign = |mut frame: [u8; LAN_FULL_SUMMARY_WIRE_LEN]| {
            let crc = crc32c(&frame[..60]);
            frame[60..64].copy_from_slice(&crc.to_le_bytes());
            frame
        };

        // Bad magic, version, verdict, ip_mode, flags, health_mask, CRC.
        let mut bad_magic = base;
        bad_magic[3] = b'X';
        assert_eq!(
            decode_lan_full_summary(&resign(bad_magic)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_ver = base;
        bad_ver[4] = 2;
        assert_eq!(
            decode_lan_full_summary(&resign(bad_ver)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_verdict = base;
        bad_verdict[5] = 3;
        assert_eq!(
            decode_lan_full_summary(&resign(bad_verdict)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_ip_mode = base;
        bad_ip_mode[6] = 6;
        assert_eq!(
            decode_lan_full_summary(&resign(bad_ip_mode)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_flags = base;
        bad_flags[7] |= 1 << 5;
        assert_eq!(
            decode_lan_full_summary(&resign(bad_flags)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_mask = base;
        let invalid_mask = valid.subsystem_health_mask | (1 << 11);
        bad_mask[16..20].copy_from_slice(&invalid_mask.to_le_bytes());
        assert_eq!(
            decode_lan_full_summary(&resign(bad_mask)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut bad_crc = base;
        bad_crc[60] ^= 0xFF;
        assert_eq!(
            decode_lan_full_summary(&bad_crc),
            Err(Status::INVALID_ARGUMENT)
        );

        // Wire coherence checks (resigned with valid CRC).
        let mut has_ip_clear_nonzero = base;
        has_ip_clear_nonzero[7] &= !LAN_FULL_SUMMARY_FLAG_HAS_ACTIVE_IP;
        assert_eq!(
            decode_lan_full_summary(&resign(has_ip_clear_nonzero)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut has_ip_set_zero = base;
        has_ip_set_zero[12..16].copy_from_slice(&[0; 4]);
        assert_eq!(
            decode_lan_full_summary(&resign(has_ip_set_zero)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut link_down_with_bit = base;
        link_down_with_bit[6] = 0; // LinkDown
        link_down_with_bit[7] = 0; // link_up = false, no IP
        link_down_with_bit[12..16].copy_from_slice(&[0; 4]);
        link_down_with_bit[16..20].copy_from_slice(&LAN_FULL_HEALTH_LINK.to_le_bytes());
        assert_eq!(
            decode_lan_full_summary(&resign(link_down_with_bit)),
            Err(Status::INVALID_ARGUMENT)
        );

        let mut acd_conflict_with_sec_bit = base;
        acd_conflict_with_sec_bit[7] |= LAN_FULL_SUMMARY_FLAG_ACD_CONFLICTED;
        assert_eq!(
            decode_lan_full_summary(&resign(acd_conflict_with_sec_bit)),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn summ_command_unicast_broadcast_fallback_and_all_thirteen_commands() {
        let mut resp = UdpDiagResponder::with_default_port();
        let snap = sample_health();
        let explicit_summ = LanFullSummarySnapshot {
            verdict: LanHealthVerdict::Ready,
            ip_mode: LanIpModeCode::DhcpBound,
            link_up: true,
            shutting_down: false,
            ptp_locked: true,
            acd_conflicted: false,
            now_ms: 50_000,
            active_ip: Some(LOCAL_IP),
            subsystem_health_mask: LAN_FULL_HEALTH_LINK
                | LAN_FULL_HEALTH_DHCP
                | LAN_FULL_HEALTH_ARP
                | LAN_FULL_HEALTH_TIME
                | LAN_FULL_HEALTH_MDNS
                | LAN_FULL_HEALTH_UDP_DIAG,
            active_subsystems: u32::from(snap.active_subsystems),
            uptime_secs: 50,
            total_diag_replies_sent: 0,
            rx_error_or_drop_count: 0,
            tx_drop_or_error_count: 0,
            arp_neighbors: 2,
            mdns_peers: 1,
            health_peers_active: 3,
            igmp_groups: 0,
            lldp_neighbors: 1,
            link_flaps: 1,
            acl_denied: 0,
            malformed_frames: 0,
        };

        let mut req = [0u8; 128];
        let mut out = [0u8; 256];

        // 1. Unicast SUMM with explicit full_summary context.
        let unicast_len = build_req(
            PEER_MAC,
            LOCAL_MAC,
            PEER_IP,
            LOCAL_IP,
            49_200,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SUMM,
            &mut req,
        );
        let ctx_explicit = UdpDiagContext::new(&snap).with_full_summary(&explicit_summ);
        let ev = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                50_000,
                &ctx_explicit,
                &mut out,
            )
            .unwrap();
        assert_eq!(ev, UdpDiagRxEvent::SummReply(UDP_DIAG_SUMM_REPLY_FRAME_LEN));
        let parsed = parse_eth_ipv4_udp(&out[..UDP_DIAG_SUMM_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed.eth.dst_mac, PEER_MAC);
        assert_eq!(parsed.ipv4.dst_ip, PEER_IP);
        assert_eq!(parsed.udp.dst_port, 49_200);
        assert_eq!(decode_lan_full_summary(parsed.payload), Ok(explicit_summ));

        // 2. Broadcast SUMM with fallback (ctx.full_summary == None).
        let bcast_len = build_req(
            PEER_MAC,
            MacAddr::BROADCAST,
            PEER_IP,
            Ipv4Addr::BROADCAST,
            49_201,
            DEFAULT_UDP_DIAG_PORT,
            &UDP_DIAG_CMD_SUMM,
            &mut req,
        );
        let ctx_fallback = UdpDiagContext::new(&snap);
        let ev_fb = resp
            .handle_ethernet_frame_with_diag_context(
                &req[..bcast_len],
                LOCAL_MAC,
                LOCAL_IP,
                55_555,
                &ctx_fallback,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_fb,
            UdpDiagRxEvent::SummReply(UDP_DIAG_SUMM_REPLY_FRAME_LEN)
        );
        let decoded_fb = decode_lan_full_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_SUMM_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert_eq!(
            decoded_fb,
            LanFullSummarySnapshot::from_health(&snap, 55_555, ms_to_secs_u32(snap.captured_ms), 1)
        );

        // 3. Legacy handle_ethernet_frame fallback on link-down health snapshot.
        let down_health = LanHealthSnapshot::zero();
        let ev_down = resp
            .handle_ethernet_frame(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                &down_health,
                &mut out,
            )
            .unwrap();
        assert_eq!(
            ev_down,
            UdpDiagRxEvent::SummReply(UDP_DIAG_SUMM_REPLY_FRAME_LEN)
        );
        let decoded_down = decode_lan_full_summary(
            parse_eth_ipv4_udp(&out[..UDP_DIAG_SUMM_REPLY_FRAME_LEN])
                .unwrap()
                .payload,
        )
        .unwrap();
        assert_eq!(
            decoded_down,
            LanFullSummarySnapshot {
                total_diag_replies_sent: 2,
                ..LanFullSummarySnapshot::zero()
            }
        );

        // 4. BUFFER_TOO_SMALL increments buffer_too_small without advancing summ_replies_sent.
        let mut small = [0u8; UDP_DIAG_SUMM_REPLY_FRAME_LEN - 1];
        assert_eq!(
            resp.handle_ethernet_frame_with_diag_context(
                &req[..unicast_len],
                LOCAL_MAC,
                LOCAL_IP,
                60_000,
                &ctx_explicit,
                &mut small,
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(resp.stats().summ_replies_sent, 3);
        assert_eq!(resp.stats().buffer_too_small, 1);

        // 5. All 13 commands through UdpDiagContext builders verify stats and ip_id.
        let fleet = LanHealthFleetSummary::zero();
        let counters = LanStackCountersSnapshot::zero();
        let lldp = LanLldpSummarySnapshot::zero();
        let time_sync = LanTimeSyncSummarySnapshot::zero();
        let mdns = LanMdnsSummarySnapshot::zero();
        let arp = LanArpSummarySnapshot::zero();
        let igmp = LanIgmpSummarySnapshot::zero();
        let secu = LanSecuSummarySnapshot::zero();
        let beacon = LanBeaconSummarySnapshot::zero();
        let dhcp = LanDhcpSummarySnapshot::zero();
        let ctx_all = UdpDiagContext::new(&snap)
            .with_fleet(&fleet)
            .with_counters(&counters)
            .with_lldp(&lldp)
            .with_time_sync(&time_sync)
            .with_mdns(&mdns)
            .with_arp(&arp)
            .with_igmp(&igmp)
            .with_secu(&secu)
            .with_beacon(&beacon)
            .with_dhcp(&dhcp)
            .with_full_summary(&explicit_summ);
        for (port_off, cmd, expected_ev) in [
            (
                100u16,
                UDP_DIAG_CMD_PING,
                UdpDiagRxEvent::PingReply(UDP_DIAG_PING_REPLY_FRAME_LEN),
            ),
            (
                101u16,
                UDP_DIAG_CMD_HEALTH,
                UdpDiagRxEvent::HealthReply(UDP_DIAG_HEALTH_REPLY_FRAME_LEN),
            ),
            (
                102u16,
                UDP_DIAG_CMD_PEER,
                UdpDiagRxEvent::PeerReply(UDP_DIAG_PEER_REPLY_FRAME_LEN),
            ),
            (
                103u16,
                UDP_DIAG_CMD_STAT,
                UdpDiagRxEvent::StatReply(UDP_DIAG_STAT_REPLY_FRAME_LEN),
            ),
            (
                104u16,
                UDP_DIAG_CMD_LLDP,
                UdpDiagRxEvent::LldpReply(UDP_DIAG_LLDP_REPLY_FRAME_LEN),
            ),
            (
                105u16,
                UDP_DIAG_CMD_TIME,
                UdpDiagRxEvent::TimeReply(UDP_DIAG_TIME_REPLY_FRAME_LEN),
            ),
            (
                106u16,
                UDP_DIAG_CMD_MDNS,
                UdpDiagRxEvent::MdnsReply(UDP_DIAG_MDNS_REPLY_FRAME_LEN),
            ),
            (
                107u16,
                UDP_DIAG_CMD_ARPS,
                UdpDiagRxEvent::ArpsReply(UDP_DIAG_ARPS_REPLY_FRAME_LEN),
            ),
            (
                108u16,
                UDP_DIAG_CMD_IGMP,
                UdpDiagRxEvent::IgmpReply(UDP_DIAG_IGMP_REPLY_FRAME_LEN),
            ),
            (
                109u16,
                UDP_DIAG_CMD_SECU,
                UdpDiagRxEvent::SecuReply(UDP_DIAG_SECU_REPLY_FRAME_LEN),
            ),
            (
                110u16,
                UDP_DIAG_CMD_BEAC,
                UdpDiagRxEvent::BeacReply(UDP_DIAG_BEAC_REPLY_FRAME_LEN),
            ),
            (
                111u16,
                UDP_DIAG_CMD_DHCP,
                UdpDiagRxEvent::DhcpReply(UDP_DIAG_DHCP_REPLY_FRAME_LEN),
            ),
            (
                112u16,
                UDP_DIAG_CMD_SUMM,
                UdpDiagRxEvent::SummReply(UDP_DIAG_SUMM_REPLY_FRAME_LEN),
            ),
        ] {
            let len = build_req(
                PEER_MAC,
                LOCAL_MAC,
                PEER_IP,
                LOCAL_IP,
                49_500 + port_off,
                DEFAULT_UDP_DIAG_PORT,
                &cmd,
                &mut req,
            );
            assert_eq!(
                resp.handle_ethernet_frame_with_diag_context(
                    &req[..len],
                    LOCAL_MAC,
                    LOCAL_IP,
                    62_000,
                    &ctx_all,
                    &mut out,
                ),
                Ok(expected_ev)
            );
        }
        let parsed_last = parse_eth_ipv4_udp(&out[..UDP_DIAG_SUMM_REPLY_FRAME_LEN]).unwrap();
        assert_eq!(parsed_last.ipv4.identification, 15);
        assert_eq!(resp.stats().ping_replies_sent, 1);
        assert_eq!(resp.stats().health_replies_sent, 1);
        assert_eq!(resp.stats().peer_replies_sent, 1);
        assert_eq!(resp.stats().stat_replies_sent, 1);
        assert_eq!(resp.stats().lldp_replies_sent, 1);
        assert_eq!(resp.stats().time_replies_sent, 1);
        assert_eq!(resp.stats().mdns_replies_sent, 1);
        assert_eq!(resp.stats().arps_replies_sent, 1);
        assert_eq!(resp.stats().igmp_replies_sent, 1);
        assert_eq!(resp.stats().secu_replies_sent, 1);
        assert_eq!(resp.stats().beac_replies_sent, 1);
        assert_eq!(resp.stats().dhcp_replies_sent, 1);
        assert_eq!(resp.stats().summ_replies_sent, 4);
        assert_eq!(resp.stats().total_replies_sent(), 16);
    }
}
