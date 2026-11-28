//! Zero-allocation `#![no_std]` UDP diagnostic responder for `"PING"`, `"HLTH"`, `"PEER"`,
//! `"STAT"`, and `"LLDP"` probes.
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
//!
//! Uses no heap allocation, `core::fmt`, floating-point math, 64-bit division, variable 64-bit
//! shifts, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::health::{LAN_HEALTH_BEACON_LEN, LanHealthSnapshot, encode_lan_health_beacon};
use crate::health_peers::LanHealthFleetSummary;
use crate::lldp::{LldpNeighbor, LldpNeighborTable};
use crate::telemetry_udp::crc32c;
use crate::udp_beacon::is_ipv4_multicast;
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
            unknown_commands: 0,
            malformed_requests: 0,
            buffer_too_small: 0,
        }
    }

    /// Returns the saturating sum of [`Self::ping_replies_sent`], [`Self::health_replies_sent`],
    /// [`Self::peer_replies_sent`], [`Self::stat_replies_sent`], and [`Self::lldp_replies_sent`].
    pub const fn total_replies_sent(&self) -> u32 {
        self.ping_replies_sent
            .saturating_add(self.health_replies_sent)
            .saturating_add(self.peer_replies_sent)
            .saturating_add(self.stat_replies_sent)
            .saturating_add(self.lldp_replies_sent)
    }
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`UdpDiagResponder::handle_ethernet_frame`],
/// [`UdpDiagResponder::handle_ethernet_frame_with_peers`],
/// [`UdpDiagResponder::handle_ethernet_frame_with_context`], or
/// [`UdpDiagResponder::handle_ethernet_frame_full`].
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
    /// Received a valid 4-byte request carrying an unknown command.
    UnknownCommand,
    /// Received a request on this responder's port with invalid IPv4/UDP fields or payload length.
    Malformed,
}

/// Zero-allocation `#![no_std]` UDP diagnostic responder answering `"PING"`, `"HLTH"`, `"PEER"`,
/// `"STAT"`, and `"LLDP"` requests.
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
    /// Delegates to [`Self::handle_ethernet_frame_full`] with
    /// `now_ms = health.captured_ms as u32`, `fleet = None`, `counters = None`, and `lldp = None`.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        health: &LanHealthSnapshot,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        self.handle_ethernet_frame_full(
            frame,
            local_mac,
            local_ip,
            health.captured_ms as u32,
            health,
            None,
            None,
            None,
            out,
        )
    }

    /// Processes an untrusted incoming Ethernet II frame with an optional fleet-peer health
    /// summary and writes any unicast reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_full`] with `counters = None` and `lldp = None`.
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
        self.handle_ethernet_frame_full(
            frame, local_mac, local_ip, now_ms, health, fleet, None, None, out,
        )
    }

    /// Processes an untrusted incoming Ethernet II frame with optional fleet-peer health summary
    /// and LAN-stack counter snapshot context, writing any unicast reply into `out`.
    ///
    /// Delegates to [`Self::handle_ethernet_frame_full`] with `lldp = None`.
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
        self.handle_ethernet_frame_full(
            frame, local_mac, local_ip, now_ms, health, fleet, counters, None, out,
        )
    }

    /// Processes an untrusted incoming Ethernet II frame with optional fleet-peer health summary,
    /// LAN-stack counter snapshot, and LLDP neighbor-table summary context, writing any unicast
    /// reply into `out`.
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
    /// - `Ok(UdpDiagRxEvent::UnknownCommand)` for valid 4-byte payloads other than `"PING"`,
    ///   `"HLTH"`, `"PEER"`, `"STAT"`, or `"LLDP"`.
    /// - `Ok(UdpDiagRxEvent::Malformed)` for fragmented packets, invalid source ports/IPs, or
    ///   non-4-byte payloads.
    /// - `Err(Status::BUFFER_TOO_SMALL)` when a valid reply does not fit in `out`.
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
            let (summary, tracker_enabled) = match fleet {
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
            let snapshot = match counters {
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
            let summary = match lldp {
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
        assert_eq!(resp.stats().total_replies_sent(), 7);
    }
}
