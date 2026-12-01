//! Zero-allocation `#![no_std]` RFC 2236 IGMPv2 host membership client.
//!
//! Builds and parses raw Ethernet II + IPv4 (with RFC 2113 Router Alert option, `IHL = 6`,
//! `TTL = 1`) + IGMPv2 Membership Query, Membership Report, and Leave Group frames without heap
//! allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{ETHERNET_HEADER_LEN, ETHERTYPE_IPV4, EthernetHeader, Ipv4Header};
use crate::icmp::{internet_checksum, verify_internet_checksum};
use crate::udp_beacon::{ipv4_multicast_mac, is_ipv4_multicast};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// IPv4 protocol number for Internet Group Management Protocol (`2`, IANA / RFC 2236).
pub const IP_PROTO_IGMP: u8 = 2;

/// IGMPv2 Membership Query message type (`0x11`, RFC 2236).
pub const IGMP_MSG_QUERY: u8 = 0x11;

/// IGMPv2 Version 2 Membership Report message type (`0x16`, RFC 2236).
pub const IGMP_MSG_V2_REPORT: u8 = 0x16;

/// IGMPv2 Leave Group message type (`0x17`, RFC 2236).
pub const IGMP_MSG_LEAVE: u8 = 0x17;

/// Fixed length in bytes of an IGMPv2 message (`8`, RFC 2236).
pub const IGMP_PACKET_LEN: usize = 8;

/// RFC 2113 IPv4 Router Alert option (`type = 0x94`, `length = 4`, `value = 0x0000`).
pub const IPV4_ROUTER_ALERT_OPTION: [u8; 4] = [0x94, 0x04, 0x00, 0x00];

/// IPv4 header length in bytes for IGMPv2 packets (`IHL = 6`: 20-byte header + 4-byte Router Alert).
pub const IGMP_IPV4_HEADER_LEN: usize = 24;

/// Total Ethernet II + IPv4 (Router Alert) + IGMPv2 frame length in bytes (`46`).
pub const IGMP_FRAME_LEN: usize = ETHERNET_HEADER_LEN + IGMP_IPV4_HEADER_LEN + IGMP_PACKET_LEN;

/// RFC 2236 all-systems multicast group address (`224.0.0.1`).
pub const IGMP_ALL_SYSTEMS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 1);

/// RFC 2236 all-routers multicast group address (`224.0.0.2`).
pub const IGMP_ALL_ROUTERS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 2);

/// Default maximum number of multicast groups tracked inline by [`IgmpV2Client`].
pub const DEFAULT_IGMP_MAX_GROUPS: usize = 4;

/// Default delay in milliseconds between unsolicited IGMPv2 Membership Reports (`1_000` ms).
pub const DEFAULT_IGMP_UNSOLICITED_DELAY_MS: u32 = 1_000;

/// Half-range threshold for wrap-safe 32-bit modular time comparisons (`2^31`).
const WRAP_HALF_MS: u32 = 0x8000_0000;

/// IPv4 flags/fragment mask covering the More Fragments (`MF`) bit and 13-bit fragment offset.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Number of unsolicited reports sent when joining a group or re-joining after link/IP change.
const IGMP_UNSOLICITED_REPORT_COUNT: u8 = 2;

/// RFC 2236 §2.2 default response window in milliseconds when `max_resp_tenths == 0` (IGMPv1).
const IGMP_V1_MAX_RESP_MS: u32 = 10_000;

/// Returns `true` when `ip` is a joinable IPv4 multicast group (`224.0.0.0/4` excluding
/// [`IGMP_ALL_SYSTEMS_GROUP`], `224.0.0.1`).
pub const fn is_joinable_multicast_group(ip: Ipv4Addr) -> bool {
    if !is_ipv4_multicast(ip) {
        return false;
    }
    let b = ip.octets();
    !(b[0] == 224 && b[1] == 0 && b[2] == 0 && b[3] == 1)
}

/// Decoded RFC 2236 IGMPv2 message extracted from a validated Ethernet II + IPv4 frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IgmpV2Message {
    /// IGMP message type octet (for example [`IGMP_MSG_QUERY`], [`IGMP_MSG_V2_REPORT`], or
    /// [`IGMP_MSG_LEAVE`]).
    pub msg_type: u8,
    /// Maximum response time in tenths of a second (meaningful for Membership Queries).
    pub max_resp_tenths: u8,
    /// Multicast group address carried in the IGMP payload (`0.0.0.0` for General Queries).
    pub group_ip: Ipv4Addr,
    /// Source IPv4 address from the outer IPv4 header.
    pub src_ip: Ipv4Addr,
    /// Destination IPv4 address from the outer IPv4 header.
    pub dst_ip: Ipv4Addr,
}

struct IgmpFrameSpec {
    src_mac: MacAddr,
    dst_mac: MacAddr,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    msg_type: u8,
    max_resp_tenths: u8,
    group_ip: Ipv4Addr,
    ip_id: u16,
}

fn encode_igmpv2_frame(spec: &IgmpFrameSpec, out: &mut [u8]) -> Result<usize> {
    if out.len() < IGMP_FRAME_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let eth = EthernetHeader {
        dst_mac: spec.dst_mac,
        src_mac: spec.src_mac,
        ethertype: ETHERTYPE_IPV4,
    };
    eth.encode(&mut out[..ETHERNET_HEADER_LEN])?;

    let ip_start = ETHERNET_HEADER_LEN;
    let ip_end = ip_start + IGMP_IPV4_HEADER_LEN;
    let total_len = (IGMP_IPV4_HEADER_LEN + IGMP_PACKET_LEN) as u16;

    // IPv4 header: version 4, IHL 6 (24 bytes with RFC 2113 Router Alert option), TTL 1, proto 2.
    out[ip_start] = 0x46;
    out[ip_start + 1] = 0;
    out[ip_start + 2..ip_start + 4].copy_from_slice(&total_len.to_be_bytes());
    out[ip_start + 4..ip_start + 6].copy_from_slice(&spec.ip_id.to_be_bytes());
    out[ip_start + 6] = 0;
    out[ip_start + 7] = 0;
    out[ip_start + 8] = 1;
    out[ip_start + 9] = IP_PROTO_IGMP;
    out[ip_start + 10] = 0;
    out[ip_start + 11] = 0;
    out[ip_start + 12..ip_start + 16].copy_from_slice(&spec.src_ip.octets());
    out[ip_start + 16..ip_start + 20].copy_from_slice(&spec.dst_ip.octets());
    out[ip_start + 20..ip_end].copy_from_slice(&IPV4_ROUTER_ALERT_OPTION);

    let ip_csum = internet_checksum(&out[ip_start..ip_end]).to_be_bytes();
    out[ip_start + 10] = ip_csum[0];
    out[ip_start + 11] = ip_csum[1];

    // 8-byte RFC 2236 IGMPv2 payload.
    let igmp_end = ip_end + IGMP_PACKET_LEN;
    out[ip_end] = spec.msg_type;
    out[ip_end + 1] = spec.max_resp_tenths;
    out[ip_end + 2] = 0;
    out[ip_end + 3] = 0;
    out[ip_end + 4..igmp_end].copy_from_slice(&spec.group_ip.octets());

    let igmp_csum = internet_checksum(&out[ip_end..igmp_end]).to_be_bytes();
    out[ip_end + 2] = igmp_csum[0];
    out[ip_end + 3] = igmp_csum[1];

    Ok(IGMP_FRAME_LEN)
}

/// Encodes an RFC 2236 IGMPv2 Membership Report (`0x16`) frame for `group_ip` into `out`.
///
/// Uses the RFC 1112 multicast MAC for `group_ip`, IPv4 destination `group_ip`, `IHL = 6` with
/// RFC 2113 Router Alert (`0x94040000`), and `TTL = 1`. Returns `Ok(IGMP_FRAME_LEN)` (`46`) on
/// success, `Err(Status::INVALID_ARGUMENT)` when `src_ip` is unspecified or `group_ip` is not a
/// joinable multicast group, or `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < IGMP_FRAME_LEN`.
pub fn build_igmpv2_report_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    group_ip: Ipv4Addr,
    ip_id: u16,
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified() || !is_joinable_multicast_group(group_ip) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(dst_mac) = ipv4_multicast_mac(group_ip) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    encode_igmpv2_frame(
        &IgmpFrameSpec {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip: group_ip,
            msg_type: IGMP_MSG_V2_REPORT,
            max_resp_tenths: 0,
            group_ip,
            ip_id,
        },
        out,
    )
}

/// Encodes an RFC 2236 IGMPv2 Leave Group (`0x17`) frame for `group_ip` into `out`.
///
/// Addresses the Ethernet and IPv4 headers to [`IGMP_ALL_ROUTERS_GROUP`] (`224.0.0.2`, MAC
/// `01:00:5e:00:00:02`) with `IHL = 6`, RFC 2113 Router Alert, and `TTL = 1`, while carrying
/// `group_ip` in the IGMP payload. Returns `Ok(IGMP_FRAME_LEN)` (`46`) on success,
/// `Err(Status::INVALID_ARGUMENT)` when `src_ip` is unspecified or `group_ip` is not a joinable
/// multicast group, or `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < IGMP_FRAME_LEN`.
pub fn build_igmpv2_leave_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    group_ip: Ipv4Addr,
    ip_id: u16,
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified() || !is_joinable_multicast_group(group_ip) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some(dst_mac) = ipv4_multicast_mac(IGMP_ALL_ROUTERS_GROUP) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    encode_igmpv2_frame(
        &IgmpFrameSpec {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip: IGMP_ALL_ROUTERS_GROUP,
            msg_type: IGMP_MSG_LEAVE,
            max_resp_tenths: 0,
            group_ip,
            ip_id,
        },
        out,
    )
}

/// Encodes an RFC 2236 IGMPv2 Membership Query (`0x11`) frame into `out`.
///
/// When `group_ip` is [`Ipv4Addr::UNSPECIFIED`], encodes a General Query addressed to
/// [`IGMP_ALL_SYSTEMS_GROUP`] (`224.0.0.1`). Otherwise encodes a Group-Specific Query addressed
/// to `group_ip`. Returns `Ok(IGMP_FRAME_LEN)` (`46`) on success, `Err(Status::INVALID_ARGUMENT)`
/// when `group_ip` is neither unspecified nor a joinable multicast group, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < IGMP_FRAME_LEN`.
pub fn build_igmpv2_query_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    group_ip: Ipv4Addr,
    max_resp_tenths: u8,
    ip_id: u16,
    out: &mut [u8],
) -> Result<usize> {
    let dst_ip = if group_ip.is_unspecified() {
        IGMP_ALL_SYSTEMS_GROUP
    } else if is_joinable_multicast_group(group_ip) {
        group_ip
    } else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let Some(dst_mac) = ipv4_multicast_mac(dst_ip) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    encode_igmpv2_frame(
        &IgmpFrameSpec {
            src_mac,
            dst_mac,
            src_ip,
            dst_ip,
            msg_type: IGMP_MSG_QUERY,
            max_resp_tenths,
            group_ip,
            ip_id,
        },
        out,
    )
}

/// Parses and validates an untrusted Ethernet II + IPv4 + IGMPv2 frame.
///
/// Returns `Err(Status::NOT_SUPPORTED)` for non-IPv4 Ethernet frames or valid IPv4 frames carrying
/// a protocol other than [`IP_PROTO_IGMP`]. Returns `Err(Status::INVALID_ARGUMENT)` for truncated
/// frames, bad IPv4 headers or checksums, IPv4 fragments, IGMP payloads shorter than
/// [`IGMP_PACKET_LEN`], or invalid IGMP one's-complement checksums.
pub fn parse_igmpv2_frame(frame: &[u8]) -> Result<IgmpV2Message> {
    let (eth, eth_payload) = EthernetHeader::parse(frame)?;
    if eth.ethertype != ETHERTYPE_IPV4 {
        return Err(Status::NOT_SUPPORTED);
    }
    let (ipv4, ip_payload) = Ipv4Header::parse(eth_payload)?;
    if ipv4.protocol != IP_PROTO_IGMP {
        return Err(Status::NOT_SUPPORTED);
    }
    if (ipv4.flags_frag_offset & IPV4_FRAG_MASK) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }
    if ip_payload.len() < IGMP_PACKET_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if !verify_internet_checksum(&ip_payload[..IGMP_PACKET_LEN]) {
        return Err(Status::INVALID_ARGUMENT);
    }

    Ok(IgmpV2Message {
        msg_type: ip_payload[0],
        max_resp_tenths: ip_payload[1],
        group_ip: Ipv4Addr::new(ip_payload[4], ip_payload[5], ip_payload[6], ip_payload[7]),
        src_ip: ipv4.src_ip,
        dst_ip: ipv4.dst_ip,
    })
}

/// Outcome of inspecting an incoming Ethernet II frame in [`IgmpV2Client::handle_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IgmpRxEvent {
    /// Non-IGMP frame or valid IGMP message that did not change client state.
    Ignored,
    /// Valid IGMPv2 General Query processed; `scheduled_reports` reports were armed or pulled earlier.
    GeneralQuery {
        /// Number of joined groups whose report timer was armed or moved earlier.
        scheduled_reports: u8,
    },
    /// Valid IGMPv2 Group-Specific Query processed for `group_ip`.
    GroupQuery {
        /// Queried multicast group address.
        group_ip: Ipv4Addr,
        /// `true` when `group_ip` is joined and a report timer was armed or moved earlier.
        scheduled: bool,
    },
    /// Another host reported a joined group, suppressing our pending report.
    ReportSuppressed {
        /// Multicast group whose pending report was suppressed.
        group_ip: Ipv4Addr,
    },
    /// Frame carried [`IP_PROTO_IGMP`] but failed IPv4, checksum, length, or query validation.
    Malformed,
}

/// Saturating protocol counters and live membership gauge for [`IgmpV2Client`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IgmpStats {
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
    /// Current number of actively joined multicast groups.
    pub active_groups: u32,
}

impl IgmpStats {
    /// Returns zeroed IGMPv2 statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            reports_sent: 0,
            leaves_sent: 0,
            queries_received: 0,
            reports_suppressed: 0,
            rejected_malformed: 0,
            active_groups: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IgmpGroupEntry {
    group_ip: Ipv4Addr,
    report_pending: bool,
    next_report_ms: u32,
    unsolicited_remaining: u8,
}

const fn is_time_due(now_ms: u32, due_ms: u32) -> bool {
    now_ms.wrapping_sub(due_ms) < WRAP_HALF_MS
}

const fn deterministic_query_delay_ms(
    group_ip: Ipv4Addr,
    local_ip: Option<Ipv4Addr>,
    slot_idx: usize,
    max_resp_ms: u32,
) -> u32 {
    if max_resp_ms <= 1 {
        return 0;
    }
    let mut h: u32 = 0x811C_9DC5;
    let g = group_ip.octets();
    let mut i = 0;
    while i < 4 {
        h ^= g[i] as u32;
        h = h.wrapping_mul(0x0100_0193);
        i += 1;
    }
    if let Some(ip) = local_ip {
        let l = ip.octets();
        let mut j = 0;
        while j < 4 {
            h ^= l[j] as u32;
            h = h.wrapping_mul(0x0100_0193);
            j += 1;
        }
    }
    h ^= slot_idx as u32;
    h = h.wrapping_mul(0x0100_0193);
    let mixed = h ^ (h >> 16);
    (mixed % max_resp_ms) / 2
}

/// Fixed-capacity zero-allocation RFC 2236 IGMPv2 multicast group membership client.
///
/// Tracks up to `MAX_GROUPS` joined multicast groups inline, sends two unsolicited Membership
/// Reports on join or link/IP re-join, responds to General and Group-Specific Queries with
/// deterministic pure-32-bit spread delays, suppresses pending reports when another host reports
/// the same group, and transmits Leave Group messages to `224.0.0.2` on leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IgmpV2Client<const MAX_GROUPS: usize = DEFAULT_IGMP_MAX_GROUPS> {
    groups: [Option<IgmpGroupEntry>; MAX_GROUPS],
    pending_leaves: [Option<Ipv4Addr>; MAX_GROUPS],
    unsolicited_delay_ms: u32,
    next_ip_id: u16,
    stats: IgmpStats,
}

impl<const MAX_GROUPS: usize> IgmpV2Client<MAX_GROUPS> {
    /// Creates an empty IGMPv2 client with [`DEFAULT_IGMP_UNSOLICITED_DELAY_MS`] (`1_000` ms).
    pub const fn new() -> Self {
        Self {
            groups: [None; MAX_GROUPS],
            pending_leaves: [None; MAX_GROUPS],
            unsolicited_delay_ms: DEFAULT_IGMP_UNSOLICITED_DELAY_MS,
            next_ip_id: 1,
            stats: IgmpStats::zero(),
        }
    }

    /// Sets the delay in milliseconds between unsolicited Membership Reports, clamping `0` to `1`.
    pub const fn with_unsolicited_delay_ms(mut self, delay_ms: u32) -> Self {
        self.unsolicited_delay_ms = if delay_ms == 0 { 1 } else { delay_ms };
        self
    }

    /// Returns the fixed maximum number of concurrent joined multicast groups (`MAX_GROUPS`).
    pub const fn capacity(&self) -> usize {
        MAX_GROUPS
    }

    /// Returns the configured unsolicited report spacing in milliseconds (`>= 1`).
    pub const fn unsolicited_delay_ms(&self) -> u32 {
        self.unsolicited_delay_ms
    }

    /// Returns the number of multicast groups currently joined.
    pub const fn group_count(&self) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < MAX_GROUPS {
            if self.groups[i].is_some() {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Returns the number of queued Leave Group frames waiting for [`Self::poll_tx`].
    pub const fn pending_leave_count(&self) -> usize {
        let mut count = 0;
        let mut i = 0;
        while i < MAX_GROUPS {
            if self.pending_leaves[i].is_some() {
                count += 1;
            }
            i += 1;
        }
        count
    }

    /// Copies up to `out.len()` currently joined multicast group addresses in slot order into
    /// `out` and returns the number written.
    pub fn snapshot_groups(&self, out: &mut [Ipv4Addr]) -> usize {
        let mut written = 0;
        for slot in &self.groups {
            if written >= out.len() {
                break;
            }
            if let Some(entry) = *slot {
                out[written] = entry.group_ip;
                written += 1;
            }
        }
        written
    }

    /// Returns `true` when `group_ip` is currently joined.
    pub const fn is_joined(&self, group_ip: Ipv4Addr) -> bool {
        let target = group_ip.to_u32();
        let mut i = 0;
        while i < MAX_GROUPS {
            if let Some(entry) = self.groups[i]
                && entry.group_ip.to_u32() == target
            {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Returns a copy of cumulative counters and the live `active_groups` count.
    pub const fn stats(&self) -> IgmpStats {
        self.stats
    }

    /// Resets cumulative protocol counters to zero while preserving the live `active_groups` count.
    pub fn reset_stats(&mut self) {
        let active = self.group_count() as u32;
        self.stats = IgmpStats::zero();
        self.stats.active_groups = active;
    }

    /// Joins `group_ip` at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Rejects addresses that are not joinable multicast groups (`224.0.0.0/4` excluding
    /// `224.0.0.1`) with `Err(Status::INVALID_ARGUMENT)`. When already joined, arms an immediate
    /// report if none is pending and returns `Ok(false)`. When newly joined, schedules two
    /// unsolicited reports spaced by `unsolicited_delay_ms`, removes any pending Leave for
    /// `group_ip`, and returns `Ok(true)`. Returns `Err(Status::NO_MEMORY)` when all `MAX_GROUPS`
    /// slots are occupied.
    pub fn join_group(&mut self, group_ip: Ipv4Addr, now_ms: u32) -> Result<bool> {
        if !is_joinable_multicast_group(group_ip) {
            return Err(Status::INVALID_ARGUMENT);
        }

        for slot in &mut self.groups {
            if let Some(entry) = slot.as_mut()
                && entry.group_ip == group_ip
            {
                if !entry.report_pending {
                    entry.report_pending = true;
                    entry.next_report_ms = now_ms;
                }
                return Ok(false);
            }
        }

        let mut inserted = false;
        for slot in &mut self.groups {
            if slot.is_none() {
                *slot = Some(IgmpGroupEntry {
                    group_ip,
                    report_pending: true,
                    next_report_ms: now_ms,
                    unsolicited_remaining: IGMP_UNSOLICITED_REPORT_COUNT,
                });
                inserted = true;
                break;
            }
        }
        if !inserted {
            return Err(Status::NO_MEMORY);
        }

        for leave_slot in &mut self.pending_leaves {
            if *leave_slot == Some(group_ip) {
                *leave_slot = None;
            }
        }
        self.stats.active_groups = self.group_count() as u32;
        Ok(true)
    }

    /// Leaves `group_ip`, queueing an RFC 2236 Leave Group frame for [`Self::poll_tx`].
    ///
    /// Returns `true` if `group_ip` was joined and removed, or `false` if it was not joined.
    pub fn leave_group(&mut self, group_ip: Ipv4Addr) -> bool {
        let mut removed = false;
        for slot in &mut self.groups {
            if let Some(entry) = *slot
                && entry.group_ip == group_ip
            {
                *slot = None;
                removed = true;
                break;
            }
        }
        if !removed {
            return false;
        }

        let mut already_queued = false;
        for leave_slot in &self.pending_leaves {
            if *leave_slot == Some(group_ip) {
                already_queued = true;
                break;
            }
        }
        if !already_queued {
            for leave_slot in &mut self.pending_leaves {
                if leave_slot.is_none() {
                    *leave_slot = Some(group_ip);
                    break;
                }
            }
        }

        self.stats.active_groups = self.group_count() as u32;
        true
    }

    /// Re-arms two unsolicited Membership Reports starting at `now_ms` for every joined group.
    ///
    /// Call on link-up or IPv4 address change so upstream IGMP-snooping switches re-learn all
    /// memberships immediately.
    pub fn schedule_rejoin_all(&mut self, now_ms: u32) {
        for slot in &mut self.groups {
            if let Some(entry) = slot.as_mut() {
                entry.report_pending = true;
                entry.next_report_ms = now_ms;
                entry.unsolicited_remaining = IGMP_UNSOLICITED_REPORT_COUNT;
            }
        }
    }

    /// Inspects an untrusted Ethernet II frame at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Non-IPv4 frames and non-IGMP IPv4 frames return [`IgmpRxEvent::Ignored`] without modifying
    /// counters. Malformed frames carrying [`IP_PROTO_IGMP`] increment
    /// [`IgmpStats::rejected_malformed`] and return [`IgmpRxEvent::Malformed`]. Valid Membership
    /// Queries arm or pull earlier report timers within the advertised Max Response Time. Valid
    /// peer Membership Reports for a joined group suppress our pending report; our own reflected
    /// reports (`local_ip == Some(msg.src_ip)`) are ignored.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_ip: Option<Ipv4Addr>,
        now_ms: u32,
    ) -> IgmpRxEvent {
        let Ok((eth, eth_payload)) = EthernetHeader::parse(frame) else {
            return IgmpRxEvent::Ignored;
        };
        if eth.ethertype != ETHERTYPE_IPV4 {
            return IgmpRxEvent::Ignored;
        }
        if eth_payload.len() < 10 || eth_payload[9] != IP_PROTO_IGMP {
            return IgmpRxEvent::Ignored;
        }

        let msg = match parse_igmpv2_frame(frame) {
            Ok(msg) => msg,
            Err(_) => {
                self.stats.rejected_malformed = self.stats.rejected_malformed.saturating_add(1);
                return IgmpRxEvent::Malformed;
            }
        };

        match msg.msg_type {
            IGMP_MSG_QUERY => {
                let max_resp_ms = if msg.max_resp_tenths == 0 {
                    IGMP_V1_MAX_RESP_MS
                } else {
                    (msg.max_resp_tenths as u32) * 100
                };

                if msg.group_ip.is_unspecified() && msg.dst_ip == IGMP_ALL_SYSTEMS_GROUP {
                    self.stats.queries_received = self.stats.queries_received.saturating_add(1);
                    let mut scheduled_reports: u8 = 0;
                    for (idx, slot) in self.groups.iter_mut().enumerate() {
                        if let Some(entry) = slot.as_mut() {
                            let delay = deterministic_query_delay_ms(
                                entry.group_ip,
                                local_ip,
                                idx,
                                max_resp_ms,
                            );
                            if schedule_entry_if_earlier(entry, now_ms, delay) {
                                scheduled_reports = scheduled_reports.saturating_add(1);
                            }
                        }
                    }
                    IgmpRxEvent::GeneralQuery { scheduled_reports }
                } else if is_joinable_multicast_group(msg.group_ip) {
                    self.stats.queries_received = self.stats.queries_received.saturating_add(1);
                    let mut scheduled = false;
                    for (idx, slot) in self.groups.iter_mut().enumerate() {
                        if let Some(entry) = slot.as_mut()
                            && entry.group_ip == msg.group_ip
                        {
                            let delay = deterministic_query_delay_ms(
                                entry.group_ip,
                                local_ip,
                                idx,
                                max_resp_ms,
                            );
                            scheduled = schedule_entry_if_earlier(entry, now_ms, delay);
                            break;
                        }
                    }
                    IgmpRxEvent::GroupQuery {
                        group_ip: msg.group_ip,
                        scheduled,
                    }
                } else {
                    self.stats.rejected_malformed = self.stats.rejected_malformed.saturating_add(1);
                    IgmpRxEvent::Malformed
                }
            }
            IGMP_MSG_V2_REPORT => {
                if let Some(own_ip) = local_ip
                    && !own_ip.is_unspecified()
                    && own_ip == msg.src_ip
                {
                    return IgmpRxEvent::Ignored;
                }
                for slot in &mut self.groups {
                    if let Some(entry) = slot.as_mut()
                        && entry.group_ip == msg.group_ip
                    {
                        if entry.report_pending {
                            entry.report_pending = false;
                            entry.unsolicited_remaining = 0;
                            self.stats.reports_suppressed =
                                self.stats.reports_suppressed.saturating_add(1);
                            return IgmpRxEvent::ReportSuppressed {
                                group_ip: msg.group_ip,
                            };
                        }
                        break;
                    }
                }
                IgmpRxEvent::Ignored
            }
            _ => IgmpRxEvent::Ignored,
        }
    }

    /// Emits the next due IGMPv2 Leave Group or Membership Report frame into `out`.
    ///
    /// Returns `Ok(None)` when `src_ip` is unspecified or no frame is due at `now_ms`. Queued
    /// Leave Group messages are drained ahead of pending Membership Reports. Returns
    /// `Err(Status::BUFFER_TOO_SMALL)` without dropping the queued frame when `out` is smaller
    /// than [`IGMP_FRAME_LEN`].
    pub fn poll_tx(
        &mut self,
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<Option<usize>> {
        if src_ip.is_unspecified() {
            return Ok(None);
        }

        for leave_slot in &mut self.pending_leaves {
            if let Some(group_ip) = *leave_slot {
                let ip_id = self.next_ip_id;
                let written = build_igmpv2_leave_frame(src_mac, src_ip, group_ip, ip_id, out)?;
                *leave_slot = None;
                self.advance_ip_id();
                self.stats.leaves_sent = self.stats.leaves_sent.saturating_add(1);
                return Ok(Some(written));
            }
        }

        for slot in &mut self.groups {
            if let Some(entry) = slot.as_mut()
                && entry.report_pending
                && is_time_due(now_ms, entry.next_report_ms)
            {
                let ip_id = self.next_ip_id;
                let written =
                    build_igmpv2_report_frame(src_mac, src_ip, entry.group_ip, ip_id, out)?;
                entry.unsolicited_remaining = entry.unsolicited_remaining.saturating_sub(1);
                if entry.unsolicited_remaining > 0 {
                    entry.next_report_ms = now_ms.wrapping_add(self.unsolicited_delay_ms);
                    entry.report_pending = true;
                } else {
                    entry.report_pending = false;
                }
                self.advance_ip_id();
                self.stats.reports_sent = self.stats.reports_sent.saturating_add(1);
                return Ok(Some(written));
            }
        }

        Ok(None)
    }

    /// Returns the earliest pending transmit deadline in milliseconds, `Some(0)` when a Leave
    /// Group frame is queued for immediate emission, or `None` when idle.
    pub const fn next_action_ms(&self) -> Option<u32> {
        let mut i = 0;
        while i < MAX_GROUPS {
            if self.pending_leaves[i].is_some() {
                return Some(0);
            }
            i += 1;
        }

        let mut earliest: Option<u32> = None;
        let mut j = 0;
        while j < MAX_GROUPS {
            if let Some(entry) = self.groups[j]
                && entry.report_pending
            {
                earliest = match earliest {
                    None => Some(entry.next_report_ms),
                    Some(cur) => {
                        if cur.wrapping_sub(entry.next_report_ms) < WRAP_HALF_MS
                            && entry.next_report_ms != cur
                        {
                            Some(entry.next_report_ms)
                        } else {
                            Some(cur)
                        }
                    }
                };
            }
            j += 1;
        }
        earliest
    }

    fn advance_ip_id(&mut self) {
        let next = self.next_ip_id.wrapping_add(1);
        self.next_ip_id = if next == 0 { 1 } else { next };
    }
}

impl<const MAX_GROUPS: usize> Default for IgmpV2Client<MAX_GROUPS> {
    fn default() -> Self {
        Self::new()
    }
}

fn schedule_entry_if_earlier(entry: &mut IgmpGroupEntry, now_ms: u32, delay_ms: u32) -> bool {
    let target_ms = now_ms.wrapping_add(delay_ms);
    if !entry.report_pending {
        entry.report_pending = true;
        entry.next_report_ms = target_ms;
        return true;
    }
    if is_time_due(now_ms, entry.next_report_ms) {
        return false;
    }
    let existing_remaining = entry.next_report_ms.wrapping_sub(now_ms);
    if delay_ms < existing_remaining {
        entry.next_report_ms = target_ms;
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{UdpFrameParams, build_eth_arp_frame, build_eth_ipv4_udp};
    use crate::link_local::ArpPacket;

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const ROUTER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const PEER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const SRC_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const ROUTER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 1);
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 77);
    const GROUP_A: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 1);
    const GROUP_B: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 2);
    const GROUP_C: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);

    #[test]
    fn constants_const_constructors_and_joinable_predicate() {
        const CLIENT: IgmpV2Client<4> = IgmpV2Client::new().with_unsolicited_delay_ms(0);
        const CAP: usize = CLIENT.capacity();
        const DELAY: u32 = CLIENT.unsolicited_delay_ms();
        const INIT_STATS: IgmpStats = CLIENT.stats();
        const INIT_NEXT: Option<u32> = CLIENT.next_action_ms();
        const JOINABLE_MCAST: bool = is_joinable_multicast_group(GROUP_A);
        const JOINABLE_ALL_SYS: bool = is_joinable_multicast_group(IGMP_ALL_SYSTEMS_GROUP);
        const JOINABLE_ALL_RTR: bool = is_joinable_multicast_group(IGMP_ALL_ROUTERS_GROUP);
        const JOINABLE_UNICAST: bool = is_joinable_multicast_group(SRC_IP);

        let cap = CAP;
        let delay = DELAY;
        let stats = INIT_STATS;
        let next = INIT_NEXT;
        let joinable_mcast = JOINABLE_MCAST;
        let joinable_all_sys = JOINABLE_ALL_SYS;
        let joinable_all_rtr = JOINABLE_ALL_RTR;
        let joinable_unicast = JOINABLE_UNICAST;

        let proto = IP_PROTO_IGMP;
        let msg_query = IGMP_MSG_QUERY;
        let msg_report = IGMP_MSG_V2_REPORT;
        let msg_leave = IGMP_MSG_LEAVE;
        let pkt_len = IGMP_PACKET_LEN;
        let router_alert = IPV4_ROUTER_ALERT_OPTION;
        let ipv4_hdr_len = IGMP_IPV4_HEADER_LEN;
        let frame_len = IGMP_FRAME_LEN;
        let all_sys = IGMP_ALL_SYSTEMS_GROUP;
        let all_rtr = IGMP_ALL_ROUTERS_GROUP;
        let max_groups = DEFAULT_IGMP_MAX_GROUPS;
        let default_delay = DEFAULT_IGMP_UNSOLICITED_DELAY_MS;

        assert_eq!(proto, 2);
        assert_eq!(msg_query, 0x11);
        assert_eq!(msg_report, 0x16);
        assert_eq!(msg_leave, 0x17);
        assert_eq!(pkt_len, 8);
        assert_eq!(router_alert, [0x94, 0x04, 0x00, 0x00]);
        assert_eq!(ipv4_hdr_len, 24);
        assert_eq!(frame_len, 46);
        assert_eq!(all_sys, Ipv4Addr::new(224, 0, 0, 1));
        assert_eq!(all_rtr, Ipv4Addr::new(224, 0, 0, 2));
        assert_eq!(max_groups, 4);
        assert_eq!(default_delay, 1_000);

        assert_eq!(cap, 4);
        assert_eq!(delay, 1);
        assert_eq!(stats, IgmpStats::zero());
        assert_eq!(next, None);
        assert!(joinable_mcast);
        assert!(!joinable_all_sys);
        assert!(joinable_all_rtr);
        assert!(!joinable_unicast);
        assert!(!is_joinable_multicast_group(Ipv4Addr::UNSPECIFIED));
        assert!(!is_joinable_multicast_group(Ipv4Addr::BROADCAST));
        assert_eq!(IgmpV2Client::<4>::default(), IgmpV2Client::<4>::new());
    }

    #[test]
    fn wire_roundtrip_report_leave_general_and_group_queries() {
        let mut buf = [0xAAu8; 64];

        // 1. IGMPv2 Membership Report (0x16): IHL=6, Router Alert 0x94040000, TTL=1, RFC 1112 MAC.
        let rpt_len =
            build_igmpv2_report_frame(SRC_MAC, SRC_IP, GROUP_A, 0x1234, &mut buf).unwrap();
        assert_eq!(rpt_len, IGMP_FRAME_LEN);
        assert_eq!(&buf[0..6], &ipv4_multicast_mac(GROUP_A).unwrap().octets());
        assert_eq!(&buf[6..12], &SRC_MAC.octets());
        assert_eq!(u16::from_be_bytes([buf[12], buf[13]]), ETHERTYPE_IPV4);
        assert_eq!(buf[14], 0x46); // Version 4, IHL 6
        assert_eq!(u16::from_be_bytes([buf[16], buf[17]]), 32); // 24 + 8
        assert_eq!(u16::from_be_bytes([buf[18], buf[19]]), 0x1234);
        assert_eq!(buf[22], 1); // TTL = 1
        assert_eq!(buf[23], IP_PROTO_IGMP);
        assert_eq!(&buf[34..38], &IPV4_ROUTER_ALERT_OPTION);
        assert!(verify_internet_checksum(&buf[14..38]));
        assert!(verify_internet_checksum(&buf[38..46]));

        let parsed_rpt = parse_igmpv2_frame(&buf[..rpt_len]).unwrap();
        assert_eq!(
            parsed_rpt,
            IgmpV2Message {
                msg_type: IGMP_MSG_V2_REPORT,
                max_resp_tenths: 0,
                group_ip: GROUP_A,
                src_ip: SRC_IP,
                dst_ip: GROUP_A,
            }
        );

        // Trailing Ethernet zero padding to 60 bytes still parses cleanly.
        buf[rpt_len..60].fill(0);
        assert_eq!(parse_igmpv2_frame(&buf[..60]).unwrap(), parsed_rpt);

        // 2. IGMPv2 Leave Group (0x17): addressed to 224.0.0.2 / 01:00:5e:00:00:02.
        let leave_len =
            build_igmpv2_leave_frame(SRC_MAC, SRC_IP, GROUP_A, 0x1235, &mut buf).unwrap();
        assert_eq!(leave_len, IGMP_FRAME_LEN);
        assert_eq!(&buf[0..6], &[0x01, 0x00, 0x5E, 0x00, 0x00, 0x02]);
        assert_eq!(&buf[34..38], &IPV4_ROUTER_ALERT_OPTION);
        assert_eq!(buf[22], 1);
        let parsed_leave = parse_igmpv2_frame(&buf[..leave_len]).unwrap();
        assert_eq!(
            parsed_leave,
            IgmpV2Message {
                msg_type: IGMP_MSG_LEAVE,
                max_resp_tenths: 0,
                group_ip: GROUP_A,
                src_ip: SRC_IP,
                dst_ip: IGMP_ALL_ROUTERS_GROUP,
            }
        );

        // 3. IGMPv2 General Query (0x11): group 0.0.0.0, dst 224.0.0.1 / 01:00:5e:00:00:01.
        let gq_len = build_igmpv2_query_frame(
            ROUTER_MAC,
            ROUTER_IP,
            Ipv4Addr::UNSPECIFIED,
            100,
            0x2000,
            &mut buf,
        )
        .unwrap();
        assert_eq!(gq_len, IGMP_FRAME_LEN);
        assert_eq!(&buf[0..6], &[0x01, 0x00, 0x5E, 0x00, 0x00, 0x01]);
        let parsed_gq = parse_igmpv2_frame(&buf[..gq_len]).unwrap();
        assert_eq!(
            parsed_gq,
            IgmpV2Message {
                msg_type: IGMP_MSG_QUERY,
                max_resp_tenths: 100,
                group_ip: Ipv4Addr::UNSPECIFIED,
                src_ip: ROUTER_IP,
                dst_ip: IGMP_ALL_SYSTEMS_GROUP,
            }
        );

        // 4. IGMPv2 Group-Specific Query (0x11): group GROUP_B, dst GROUP_B.
        let sq_len =
            build_igmpv2_query_frame(ROUTER_MAC, ROUTER_IP, GROUP_B, 10, 0x2001, &mut buf).unwrap();
        assert_eq!(sq_len, IGMP_FRAME_LEN);
        assert_eq!(&buf[0..6], &ipv4_multicast_mac(GROUP_B).unwrap().octets());
        let parsed_sq = parse_igmpv2_frame(&buf[..sq_len]).unwrap();
        assert_eq!(
            parsed_sq,
            IgmpV2Message {
                msg_type: IGMP_MSG_QUERY,
                max_resp_tenths: 10,
                group_ip: GROUP_B,
                src_ip: ROUTER_IP,
                dst_ip: GROUP_B,
            }
        );

        // 5. Validation errors on builders.
        assert_eq!(
            build_igmpv2_report_frame(SRC_MAC, Ipv4Addr::UNSPECIFIED, GROUP_A, 1, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_igmpv2_report_frame(SRC_MAC, SRC_IP, IGMP_ALL_SYSTEMS_GROUP, 1, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_igmpv2_report_frame(SRC_MAC, SRC_IP, SRC_IP, 1, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_igmpv2_report_frame(SRC_MAC, SRC_IP, GROUP_A, 1, &mut buf[..IGMP_FRAME_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            build_igmpv2_leave_frame(SRC_MAC, Ipv4Addr::UNSPECIFIED, GROUP_A, 1, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_igmpv2_leave_frame(SRC_MAC, SRC_IP, GROUP_A, 1, &mut buf[..IGMP_FRAME_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            build_igmpv2_query_frame(ROUTER_MAC, ROUTER_IP, SRC_IP, 10, 1, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_igmpv2_query_frame(
                ROUTER_MAC,
                ROUTER_IP,
                Ipv4Addr::UNSPECIFIED,
                10,
                1,
                &mut buf[..IGMP_FRAME_LEN - 1]
            ),
            Err(Status::BUFFER_TOO_SMALL)
        );
    }

    #[test]
    fn unsolicited_join_cadence_leave_and_capacity_limit() {
        let mut client: IgmpV2Client<2> = IgmpV2Client::new().with_unsolicited_delay_ms(500);
        let mut tx_buf = [0u8; 64];

        // Rejects non-joinable addresses.
        assert_eq!(
            client.join_group(IGMP_ALL_SYSTEMS_GROUP, 1_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.join_group(SRC_IP, 1_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(client.group_count(), 0);

        // Join GROUP_A -> newly inserted (true), immediate report due at 1_000.
        assert_eq!(client.join_group(GROUP_A, 1_000), Ok(true));
        assert!(client.is_joined(GROUP_A));
        assert_eq!(client.group_count(), 1);
        assert_eq!(client.stats().active_groups, 1);
        assert_eq!(client.next_action_ms(), Some(1_000));

        // Unspecified source IP suppresses emission without losing the pending report.
        assert_eq!(
            client.poll_tx(SRC_MAC, Ipv4Addr::UNSPECIFIED, 1_000, &mut tx_buf),
            Ok(None)
        );

        // Small output buffer fails closed without losing the pending report.
        assert_eq!(
            client.poll_tx(SRC_MAC, SRC_IP, 1_000, &mut tx_buf[..IGMP_FRAME_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // First unsolicited report emits immediately at t=1_000; second scheduled at t=1_500.
        let len1 = client
            .poll_tx(SRC_MAC, SRC_IP, 1_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(len1, IGMP_FRAME_LEN);
        let msg1 = parse_igmpv2_frame(&tx_buf[..len1]).unwrap();
        assert_eq!(msg1.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(msg1.group_ip, GROUP_A);
        assert_eq!(client.next_action_ms(), Some(1_500));
        assert_eq!(
            client.poll_tx(SRC_MAC, SRC_IP, 1_499, &mut tx_buf),
            Ok(None)
        );

        // Second unsolicited report emits at t=1_500; client becomes idle afterward.
        let len2 = client
            .poll_tx(SRC_MAC, SRC_IP, 1_500, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(len2, IGMP_FRAME_LEN);
        assert_eq!(client.next_action_ms(), None);
        assert_eq!(
            client.poll_tx(SRC_MAC, SRC_IP, 2_000, &mut tx_buf),
            Ok(None)
        );
        assert_eq!(client.stats().reports_sent, 2);

        // Re-joining already-joined GROUP_A returns Ok(false) and schedules 1 immediate report.
        assert_eq!(client.join_group(GROUP_A, 2_000), Ok(false));
        assert_eq!(client.next_action_ms(), Some(2_000));
        let len3 = client
            .poll_tx(SRC_MAC, SRC_IP, 2_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(len3, IGMP_FRAME_LEN);
        assert_eq!(client.next_action_ms(), None);
        assert_eq!(client.stats().reports_sent, 3);

        // Fill second slot with GROUP_B; third group hits NO_MEMORY.
        assert_eq!(client.join_group(GROUP_B, 2_100), Ok(true));
        assert_eq!(client.join_group(GROUP_C, 2_100), Err(Status::NO_MEMORY));
        assert_eq!(client.group_count(), 2);

        // Leave GROUP_A -> queues Leave (next_action_ms == Some(0)) and emits ahead of reports.
        assert!(client.leave_group(GROUP_A));
        assert!(!client.leave_group(GROUP_A));
        assert!(!client.is_joined(GROUP_A));
        assert_eq!(client.stats().active_groups, 1);
        assert_eq!(client.next_action_ms(), Some(0));

        let leave_len = client
            .poll_tx(SRC_MAC, SRC_IP, 2_100, &mut tx_buf)
            .unwrap()
            .unwrap();
        let leave_msg = parse_igmpv2_frame(&tx_buf[..leave_len]).unwrap();
        assert_eq!(leave_msg.msg_type, IGMP_MSG_LEAVE);
        assert_eq!(leave_msg.group_ip, GROUP_A);
        assert_eq!(leave_msg.dst_ip, IGMP_ALL_ROUTERS_GROUP);
        assert_eq!(client.stats().leaves_sent, 1);

        // Next poll emits GROUP_B's pending report.
        let rpt_b_len = client
            .poll_tx(SRC_MAC, SRC_IP, 2_100, &mut tx_buf)
            .unwrap()
            .unwrap();
        let rpt_b = parse_igmpv2_frame(&tx_buf[..rpt_b_len]).unwrap();
        assert_eq!(rpt_b.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(rpt_b.group_ip, GROUP_B);

        // Leaving and immediately re-joining cancels the queued Leave.
        assert!(client.leave_group(GROUP_B));
        assert_eq!(client.next_action_ms(), Some(0));
        assert_eq!(client.join_group(GROUP_B, 2_200), Ok(true));
        assert_eq!(client.next_action_ms(), Some(2_200));
        let rpt_rejoin_len = client
            .poll_tx(SRC_MAC, SRC_IP, 2_200, &mut tx_buf)
            .unwrap()
            .unwrap();
        assert_eq!(
            parse_igmpv2_frame(&tx_buf[..rpt_rejoin_len])
                .unwrap()
                .msg_type,
            IGMP_MSG_V2_REPORT
        );
        assert_eq!(client.stats().leaves_sent, 1);

        // reset_stats clears counters but keeps live active_groups gauge.
        client.reset_stats();
        assert_eq!(client.stats().reports_sent, 0);
        assert_eq!(client.stats().leaves_sent, 0);
        assert_eq!(client.stats().active_groups, 1);
    }

    #[test]
    fn query_scheduling_peer_suppression_and_own_report_non_suppression() {
        let mut client: IgmpV2Client<4> = IgmpV2Client::new().with_unsolicited_delay_ms(500);
        let mut rx_buf = [0u8; 64];
        let mut tx_buf = [0u8; 64];

        client.join_group(GROUP_A, 1_000).unwrap();
        client.join_group(GROUP_B, 1_000).unwrap();

        // Drain both unsolicited reports for both groups so client is idle.
        for t in [1_000u32, 1_000, 1_500, 1_500] {
            assert!(
                client
                    .poll_tx(SRC_MAC, SRC_IP, t, &mut tx_buf)
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(client.next_action_ms(), None);

        // 1. General Query (max_resp_tenths = 20 -> 2_000 ms) schedules both joined groups.
        let gq_len = build_igmpv2_query_frame(
            ROUTER_MAC,
            ROUTER_IP,
            Ipv4Addr::UNSPECIFIED,
            20,
            1,
            &mut rx_buf,
        )
        .unwrap();
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..gq_len], Some(SRC_IP), 5_000),
            IgmpRxEvent::GeneralQuery {
                scheduled_reports: 2,
            }
        );
        assert_eq!(client.stats().queries_received, 1);
        let due_a_or_b = client.next_action_ms().unwrap();
        assert!((5_000..7_000).contains(&due_a_or_b));

        // 2. Own reflected report for GROUP_A must NOT suppress our pending report!
        let own_rpt_len =
            build_igmpv2_report_frame(SRC_MAC, SRC_IP, GROUP_A, 2, &mut rx_buf).unwrap();
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..own_rpt_len], Some(SRC_IP), 5_010),
            IgmpRxEvent::Ignored
        );
        assert_eq!(client.stats().reports_suppressed, 0);

        // 3. Peer host report for GROUP_A DOES suppress our pending report for GROUP_A.
        let peer_rpt_len =
            build_igmpv2_report_frame(PEER_MAC, PEER_IP, GROUP_A, 3, &mut rx_buf).unwrap();
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..peer_rpt_len], Some(SRC_IP), 5_020),
            IgmpRxEvent::ReportSuppressed { group_ip: GROUP_A }
        );
        assert_eq!(client.stats().reports_suppressed, 1);

        // A second peer report for GROUP_A while no longer pending is Ignored.
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..peer_rpt_len], Some(SRC_IP), 5_025),
            IgmpRxEvent::Ignored
        );
        assert_eq!(client.stats().reports_suppressed, 1);

        // Advance past Max Response Time: only GROUP_B emits a report!
        let emitted = client
            .poll_tx(SRC_MAC, SRC_IP, 7_000, &mut tx_buf)
            .unwrap()
            .unwrap();
        let msg = parse_igmpv2_frame(&tx_buf[..emitted]).unwrap();
        assert_eq!(msg.msg_type, IGMP_MSG_V2_REPORT);
        assert_eq!(msg.group_ip, GROUP_B);
        assert_eq!(
            client.poll_tx(SRC_MAC, SRC_IP, 7_000, &mut tx_buf),
            Ok(None)
        );

        // 4. Group-Specific Query for joined GROUP_A (max_resp_tenths = 0 -> 10_000 ms IGMPv1).
        let sq_a_len =
            build_igmpv2_query_frame(ROUTER_MAC, ROUTER_IP, GROUP_A, 0, 4, &mut rx_buf).unwrap();
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..sq_a_len], Some(SRC_IP), 8_000),
            IgmpRxEvent::GroupQuery {
                group_ip: GROUP_A,
                scheduled: true,
            }
        );
        let due_v1 = client.next_action_ms().unwrap();
        assert!((8_000..18_000).contains(&due_v1));

        // 5. Group-Specific Query for non-joined GROUP_C records query but schedules nothing.
        let sq_c_len =
            build_igmpv2_query_frame(ROUTER_MAC, ROUTER_IP, GROUP_C, 10, 5, &mut rx_buf).unwrap();
        assert_eq!(
            client.handle_ethernet_frame(&rx_buf[..sq_c_len], Some(SRC_IP), 8_010),
            IgmpRxEvent::GroupQuery {
                group_ip: GROUP_C,
                scheduled: false,
            }
        );
        assert_eq!(client.stats().queries_received, 3);
    }

    #[test]
    fn malformed_igmp_rejected_and_non_igmp_passthrough() {
        let mut client: IgmpV2Client<4> = IgmpV2Client::new();
        let mut buf = [0u8; 128];

        // 1. ARP frame passes through as Ignored without incrementing rejected_malformed.
        let arp = ArpPacket::probe(SRC_MAC, SRC_IP);
        let arp_len = build_eth_arp_frame(SRC_MAC, MacAddr::BROADCAST, &arp, &mut buf).unwrap();
        assert_eq!(
            parse_igmpv2_frame(&buf[..arp_len]),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            client.handle_ethernet_frame(&buf[..arp_len], Some(SRC_IP), 100),
            IgmpRxEvent::Ignored
        );

        // 2. Valid UDP frame passes through as Ignored without incrementing rejected_malformed.
        let udp_params = UdpFrameParams::new(PEER_MAC, SRC_MAC, PEER_IP, SRC_IP, 40_000, 5_800);
        let udp_len = build_eth_ipv4_udp(&udp_params, b"hello", &mut buf).unwrap();
        assert_eq!(
            parse_igmpv2_frame(&buf[..udp_len]),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            client.handle_ethernet_frame(&buf[..udp_len], Some(SRC_IP), 110),
            IgmpRxEvent::Ignored
        );
        assert_eq!(client.stats().rejected_malformed, 0);

        // 3. Corrupted IGMP checksum -> Malformed.
        let gq_len = build_igmpv2_query_frame(
            ROUTER_MAC,
            ROUTER_IP,
            Ipv4Addr::UNSPECIFIED,
            10,
            1,
            &mut buf,
        )
        .unwrap();
        let mut bad_csum = buf;
        bad_csum[41] ^= 0x01;
        assert_eq!(
            parse_igmpv2_frame(&bad_csum[..gq_len]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.handle_ethernet_frame(&bad_csum[..gq_len], Some(SRC_IP), 120),
            IgmpRxEvent::Malformed
        );

        // 4. Corrupted IPv4 header checksum on an IGMP-proto frame -> Malformed.
        let mut bad_ip_csum = buf;
        bad_ip_csum[24] ^= 0xFF;
        assert_eq!(
            client.handle_ethernet_frame(&bad_ip_csum[..gq_len], Some(SRC_IP), 130),
            IgmpRxEvent::Malformed
        );

        // 5. Fragmented IPv4 IGMP frame (MF bit set, valid IPv4 checksum) -> Malformed.
        let mut frag = buf;
        frag[20] = 0x20; // MF flag set
        frag[24] = 0;
        frag[25] = 0;
        let ip_csum = internet_checksum(&frag[14..38]).to_be_bytes();
        frag[24] = ip_csum[0];
        frag[25] = ip_csum[1];
        assert_eq!(
            parse_igmpv2_frame(&frag[..gq_len]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.handle_ethernet_frame(&frag[..gq_len], Some(SRC_IP), 140),
            IgmpRxEvent::Malformed
        );

        // 6. Truncated IGMP payload (< 8 bytes, valid IPv4 total_len = 28) -> Malformed.
        let mut short_igmp = buf;
        short_igmp[16..18].copy_from_slice(&28u16.to_be_bytes());
        short_igmp[24] = 0;
        short_igmp[25] = 0;
        let short_csum = internet_checksum(&short_igmp[14..38]).to_be_bytes();
        short_igmp[24] = short_csum[0];
        short_igmp[25] = short_csum[1];
        assert_eq!(
            parse_igmpv2_frame(&short_igmp[..42]),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            client.handle_ethernet_frame(&short_igmp[..42], Some(SRC_IP), 150),
            IgmpRxEvent::Malformed
        );

        assert_eq!(client.stats().rejected_malformed, 4);
    }

    #[test]
    fn wrap_safe_u32_max_timestamps_and_rejoin_all() {
        let mut client: IgmpV2Client<4> = IgmpV2Client::new().with_unsolicited_delay_ms(500);
        let mut tx_buf = [0u8; 64];

        let t0 = u32::MAX - 200;
        client.join_group(GROUP_A, t0).unwrap();
        assert_eq!(client.next_action_ms(), Some(t0));

        // Report #1 at u32::MAX - 200 schedules report #2 across rollover at 299.
        assert!(
            client
                .poll_tx(SRC_MAC, SRC_IP, t0, &mut tx_buf)
                .unwrap()
                .is_some()
        );
        let expected_second = t0.wrapping_add(500);
        assert_eq!(expected_second, 299);
        assert_eq!(client.next_action_ms(), Some(299));

        assert_eq!(
            client.poll_tx(SRC_MAC, SRC_IP, u32::MAX, &mut tx_buf),
            Ok(None)
        );
        assert_eq!(client.poll_tx(SRC_MAC, SRC_IP, 298, &mut tx_buf), Ok(None));
        assert!(
            client
                .poll_tx(SRC_MAC, SRC_IP, 299, &mut tx_buf)
                .unwrap()
                .is_some()
        );
        assert_eq!(client.next_action_ms(), None);

        // schedule_rejoin_all re-arms two unsolicited reports across rollover again.
        client.schedule_rejoin_all(u32::MAX - 10);
        assert_eq!(client.next_action_ms(), Some(u32::MAX - 10));
        assert!(
            client
                .poll_tx(SRC_MAC, SRC_IP, u32::MAX - 10, &mut tx_buf)
                .unwrap()
                .is_some()
        );
        assert_eq!(client.next_action_ms(), Some(489));
        assert!(
            client
                .poll_tx(SRC_MAC, SRC_IP, 489, &mut tx_buf)
                .unwrap()
                .is_some()
        );
        assert_eq!(client.next_action_ms(), None);
        assert_eq!(client.stats().reports_sent, 4);
    }

    #[test]
    fn pending_leave_count_and_snapshot_groups() {
        const EMPTY: IgmpV2Client<4> = IgmpV2Client::new();
        const EMPTY_LEAVES: usize = EMPTY.pending_leave_count();
        assert_eq!(EMPTY_LEAVES, 0);

        let mut client: IgmpV2Client<4> = IgmpV2Client::new();
        let mut out = [Ipv4Addr::UNSPECIFIED; 4];
        assert_eq!(client.snapshot_groups(&mut out), 0);
        assert_eq!(client.snapshot_groups(&mut []), 0);
        assert_eq!(client.pending_leave_count(), 0);

        client.join_group(GROUP_A, 100).unwrap();
        client.join_group(GROUP_B, 100).unwrap();
        client.join_group(GROUP_C, 100).unwrap();

        // Full snapshot preserves slot order.
        assert_eq!(client.snapshot_groups(&mut out), 3);
        assert_eq!(&out[..3], &[GROUP_A, GROUP_B, GROUP_C]);

        // Short destination buffer truncates cleanly without modifying remaining slots.
        let mut short = [Ipv4Addr::UNSPECIFIED; 2];
        assert_eq!(client.snapshot_groups(&mut short), 2);
        assert_eq!(short, [GROUP_A, GROUP_B]);

        // Leaving middle slot keeps remaining groups in slot order and increments pending_leave_count.
        assert!(client.leave_group(GROUP_B));
        assert_eq!(client.pending_leave_count(), 1);
        out = [Ipv4Addr::UNSPECIFIED; 4];
        assert_eq!(client.snapshot_groups(&mut out), 2);
        assert_eq!(&out[..2], &[GROUP_A, GROUP_C]);

        // Leaving a second group increments pending_leave_count to 2.
        assert!(client.leave_group(GROUP_A));
        assert_eq!(client.pending_leave_count(), 2);

        // Re-joining GROUP_B cancels its queued leave and reuses the first free slot (slot 0).
        assert_eq!(client.join_group(GROUP_B, 200), Ok(true));
        assert_eq!(client.pending_leave_count(), 1);
        out = [Ipv4Addr::UNSPECIFIED; 4];
        assert_eq!(client.snapshot_groups(&mut out), 2);
        assert_eq!(&out[..2], &[GROUP_B, GROUP_C]);

        // Draining the queued Leave via poll_tx reduces pending_leave_count to 0.
        let mut tx_buf = [0u8; 64];
        let leave_len = client
            .poll_tx(SRC_MAC, SRC_IP, 200, &mut tx_buf)
            .unwrap()
            .unwrap();
        let msg = parse_igmpv2_frame(&tx_buf[..leave_len]).unwrap();
        assert_eq!(msg.msg_type, IGMP_MSG_LEAVE);
        assert_eq!(msg.group_ip, GROUP_A);
        assert_eq!(client.pending_leave_count(), 0);
    }
}
