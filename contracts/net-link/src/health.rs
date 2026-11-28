//! Zero-allocation `#![no_std]` unified LAN service stack health summary, binary beacon codec,
//! and `/v1/net/health` JSON writer.
//!
//! [`LanHealthSnapshot`] aggregates carrier state, IPv4 provisioning mode, active subsystem
//! presence, neighbor and peer gauges, conflict/ACL/malformed counters, protocol reply counts,
//! and IEEE 1588v2 PTPv2 clock lock telemetry from [`crate::LanServiceStack`] into a single
//! `Copy` summary struct with a deterministic [`LanHealthVerdict`]. [`encode_lan_health_beacon`]
//! and [`decode_lan_health_beacon`] serialize snapshots into a fixed 64-byte little-endian
//! `"NLH1"` wire frame protected by Castagnoli CRC-32C, and [`write_lan_health_json`] renders the
//! `/v1/net/health` JSON object without `core::fmt`. Uses no heap allocation, floating-point math,
//! 64-bit division, variable 64-bit shifts, or `unsafe` code.

use crate::Ipv4Addr;
use crate::acd::AcdState;
use crate::auto_ip::AutoIpMode;
use crate::dhcpv4_client::Dhcpv4Lease;
use crate::telemetry_udp::crc32c;
use lemnos_contract_mcu_registry::DeviceHealth;
use lemnos_core::{Result, Status};

/// Magic 4-byte prefix for 64-byte LAN health UDP beacons (`"NLH1"`).
pub const LAN_HEALTH_BEACON_MAGIC: [u8; 4] = *b"NLH1";

/// Wire protocol version for `"NLH1"` LAN health beacons (`1`).
pub const LAN_HEALTH_BEACON_VERSION: u8 = 1;

/// Fixed wire length in bytes of an encoded `"NLH1"` LAN health beacon (`64`).
///
/// Fits directly inside a 64-byte [`crate::UdpBroadcastBeacon`] inline payload buffer.
pub const LAN_HEALTH_BEACON_LEN: usize = 64;

/// Upper bound in bytes for [`write_lan_health_json`] output across worst-case field values
/// (`1024`; the theoretical maximum with `u64::MAX`, three `i64::MIN` PTP fields, ten `u32::MAX`
/// counters, five `u16::MAX` gauges, and `255.255.255.255` is 800 bytes).
pub const LAN_HEALTH_JSON_MAX_LEN: usize = 1024;

/// Beacon flag bit indicating link carrier is up.
pub const LAN_HEALTH_FLAG_LINK_UP: u8 = 1 << 0;

/// Beacon flag bit indicating graceful stack shutdown is in progress.
pub const LAN_HEALTH_FLAG_SHUTTING_DOWN: u8 = 1 << 1;

/// Beacon flag bit indicating the PTPv2 slave clock is locked.
pub const LAN_HEALTH_FLAG_PTP_LOCKED: u8 = 1 << 2;

/// Beacon flag bit indicating an active IPv4 address is present in `[10..14]`.
pub const LAN_HEALTH_FLAG_HAS_ACTIVE_IP: u8 = 1 << 3;

/// Beacon flag bit indicating `ptp_offset_ns` in `[44..52]` is valid.
pub const LAN_HEALTH_FLAG_HAS_PTP_OFFSET: u8 = 1 << 4;

/// Beacon flag bit indicating `ptp_mean_path_delay_ns` in `[52..60]` is valid.
pub const LAN_HEALTH_FLAG_HAS_PTP_DELAY: u8 = 1 << 5;

/// Beacon flag bit indicating RFC 5227 ACD is currently in [`AcdState::Conflicted`].
pub const LAN_HEALTH_FLAG_ACD_CONFLICTED: u8 = 1 << 6;

/// Mask of defined `"NLH1"` beacon flag bits (`0..=6`; bit 7 is reserved and must be `0`).
const LAN_HEALTH_FLAGS_DEFINED_MASK: u8 = LAN_HEALTH_FLAG_LINK_UP
    | LAN_HEALTH_FLAG_SHUTTING_DOWN
    | LAN_HEALTH_FLAG_PTP_LOCKED
    | LAN_HEALTH_FLAG_HAS_ACTIVE_IP
    | LAN_HEALTH_FLAG_HAS_PTP_OFFSET
    | LAN_HEALTH_FLAG_HAS_PTP_DELAY
    | LAN_HEALTH_FLAG_ACD_CONFLICTED;

/// Subsystem bitmask bit for automatic IPv4 configuration (DHCPv4 + RFC 3927 link-local).
pub const LAN_SUBSYSTEM_AUTO_IP: u16 = 1 << 0;

/// Subsystem bitmask bit for ARP responder and neighbor cache.
pub const LAN_SUBSYSTEM_ARP: u16 = 1 << 1;

/// Subsystem bitmask bit for ICMPv4 Echo responder.
pub const LAN_SUBSYSTEM_ICMP: u16 = 1 << 2;

/// Subsystem bitmask bit for mDNS/DNS-SD discovery service.
pub const LAN_SUBSYSTEM_MDNS: u16 = 1 << 3;

/// Subsystem bitmask bit for SNTPv4 server responder.
pub const LAN_SUBSYSTEM_SNTP: u16 = 1 << 4;

/// Subsystem bitmask bit for IEEE 1588v2 PTPv2 slave clock client.
pub const LAN_SUBSYSTEM_PTP: u16 = 1 << 5;

/// Subsystem bitmask bit for RFC 2236 IGMPv2 multicast membership client.
pub const LAN_SUBSYSTEM_IGMP: u16 = 1 << 6;

/// Subsystem bitmask bit for IEEE 802.1AB LLDP transmit advertiser.
pub const LAN_SUBSYSTEM_LLDP_TX: u16 = 1 << 7;

/// Subsystem bitmask bit for IEEE 802.1AB LLDP receive neighbor table.
pub const LAN_SUBSYSTEM_LLDP_RX: u16 = 1 << 8;

/// Subsystem bitmask bit for RFC 5227 IPv4 Address Conflict Detection monitor.
pub const LAN_SUBSYSTEM_ACD: u16 = 1 << 9;

/// Subsystem bitmask bit for fail-closed network access control filter.
pub const LAN_SUBSYSTEM_ACL: u16 = 1 << 10;

/// Subsystem bitmask bit for periodic UDP broadcast/multicast beacon transmitter.
pub const LAN_SUBSYSTEM_BEACON_TX: u16 = 1 << 11;

/// Subsystem bitmask bit for UDP broadcast/multicast beacon receiver.
pub const LAN_SUBSYSTEM_BEACON_RX: u16 = 1 << 12;

/// Subsystem bitmask bit for Wake-on-LAN magic packet detector.
pub const LAN_SUBSYSTEM_WOL: u16 = 1 << 13;

/// Subsystem bitmask bit for remote LAN peer health table.
pub const LAN_SUBSYSTEM_HEALTH_PEERS: u16 = 1 << 14;

/// Subsystem bitmask bit for UDP diagnostic `"PING"` / `"HLTH"` responder.
pub const LAN_SUBSYSTEM_UDP_DIAG: u16 = 1 << 15;

/// Deterministic operational health verdict for [`crate::LanServiceStack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LanHealthVerdict {
    /// Carrier is up, an active non-fallback IPv4 address is assigned, not shutting down, no
    /// active ACD conflict, PTP is locked when installed, and no conflicts, ACL denials, or
    /// malformed frames have been recorded.
    Ready,
    /// Carrier is up with an active IPv4 address, not shutting down, and not retreated in ACD,
    /// but at least one degraded condition holds (link-local fallback, unlocked PTP, recorded ACD
    /// conflict or retreat, ACL denial, or malformed frame).
    Degraded,
    /// Carrier is down, stack is shutting down, no IPv4 address is active, or ACD retreated into
    /// [`AcdState::Conflicted`].
    #[default]
    Faulted,
}

impl LanHealthVerdict {
    /// Returns `true` when this verdict is [`LanHealthVerdict::Ready`].
    pub const fn is_ready(self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Returns `true` when this verdict is [`LanHealthVerdict::Degraded`].
    pub const fn is_degraded(self) -> bool {
        matches!(self, Self::Degraded)
    }

    /// Returns `true` when this verdict is [`LanHealthVerdict::Faulted`].
    pub const fn is_faulted(self) -> bool {
        matches!(self, Self::Faulted)
    }

    /// Maps this verdict into the registry-level [`DeviceHealth`] classification.
    pub const fn to_device_health(self) -> DeviceHealth {
        match self {
            Self::Ready => DeviceHealth::Healthy,
            Self::Degraded => DeviceHealth::Degraded,
            Self::Faulted => DeviceHealth::Faulted,
        }
    }

    /// Returns the canonical lowercase JSON wire name for this verdict.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Degraded => "degraded",
            Self::Faulted => "faulted",
        }
    }
}

/// Point-in-time `Copy` health summary aggregating all active L2/L3/L4 subsystems of
/// [`crate::LanServiceStack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanHealthSnapshot {
    /// Monotonic timestamp in milliseconds when this snapshot was captured.
    pub captured_ms: u64,
    /// Overall deterministic health verdict derived from [`Self::classify_verdict`].
    pub verdict: LanHealthVerdict,
    /// Bitmask of active `LAN_SUBSYSTEM_*` flags installed on the stack.
    pub active_subsystems: u16,
    /// `true` when the link carrier is currently up.
    pub link_up: bool,
    /// `true` when graceful shutdown has been initiated on the stack.
    pub shutting_down: bool,
    /// Active IPv4 address assigned to the stack, if any.
    pub active_ip: Option<Ipv4Addr>,
    /// Current [`AutoIpMode`] of the IPv4 address manager.
    pub auto_ip_mode: AutoIpMode,
    /// Number of active (non-expired) ARP neighbors at `captured_ms`.
    pub arp_neighbors: u16,
    /// Number of active (non-expired) discovered mDNS peers at `captured_ms`.
    pub mdns_peers: u16,
    /// Number of active (non-expired) LLDP neighbors at `captured_ms` (`0` when LLDP RX is absent).
    pub lldp_neighbors: u16,
    /// Number of joined IGMPv2 multicast groups (`0` when IGMP is absent).
    pub igmp_groups: u16,
    /// Current RFC 5227 [`AcdState`] when an ACD monitor is installed.
    pub acd_state: Option<AcdState>,
    /// Total RFC 5227 address conflicts detected.
    pub acd_conflicts: u32,
    /// Total RFC 5227 conflict retreats recorded.
    pub acd_retreats: u32,
    /// Total frames denied by the installed ACL filter.
    pub acl_denied: u32,
    /// Saturating sum of malformed frame counters across ACL, PTP, IGMP, LLDP RX, beacon RX,
    /// health peers, WoL, UDP diagnostics, and the link responder.
    pub malformed_frames: u32,
    /// Total ARP reply frames emitted by the link responder.
    pub arp_replies_sent: u32,
    /// Total ICMPv4 Echo Reply frames emitted by the link responder.
    pub icmp_echo_replies_sent: u32,
    /// Total SNTPv4 server reply frames emitted by the link responder.
    pub sntp_replies_sent: u32,
    /// Total UDP beacon frames emitted by the beacon transmitter.
    pub beacon_tx_frames: u32,
    /// Total UDP beacon frames accepted by the beacon receiver.
    pub beacon_rx_accepted: u32,
    /// Total Wake-on-LAN magic packets matched by the WoL detector.
    pub wol_wakes_matched: u32,
    /// `true` when a PTPv2 client is installed and locked within its sync timeout at `captured_ms`.
    pub ptp_locked: bool,
    /// Latest instantaneous PTPv2 `offsetFromMaster` in nanoseconds, if a sample exists.
    pub ptp_offset_ns: Option<i64>,
    /// Latest instantaneous PTPv2 `meanPathDelay` in nanoseconds, if a sample exists.
    pub ptp_mean_path_delay_ns: Option<i64>,
    /// Latest exponentially smoothed PTPv2 clock offset in nanoseconds, if a sample exists.
    pub ptp_smoothed_offset_ns: Option<i64>,
    /// Total PTPv2 clock sample updates recorded.
    pub ptp_clock_updates: u32,
}

impl LanHealthSnapshot {
    /// Returns a zeroed faulted health snapshot usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            captured_ms: 0,
            verdict: LanHealthVerdict::Faulted,
            active_subsystems: 0,
            link_up: false,
            shutting_down: false,
            active_ip: None,
            auto_ip_mode: AutoIpMode::LinkDown,
            arp_neighbors: 0,
            mdns_peers: 0,
            lldp_neighbors: 0,
            igmp_groups: 0,
            acd_state: None,
            acd_conflicts: 0,
            acd_retreats: 0,
            acl_denied: 0,
            malformed_frames: 0,
            arp_replies_sent: 0,
            icmp_echo_replies_sent: 0,
            sntp_replies_sent: 0,
            beacon_tx_frames: 0,
            beacon_rx_accepted: 0,
            wol_wakes_matched: 0,
            ptp_locked: false,
            ptp_offset_ns: None,
            ptp_mean_path_delay_ns: None,
            ptp_smoothed_offset_ns: None,
            ptp_clock_updates: 0,
        }
    }

    /// Returns `true` when every subsystem bit in `mask` is set in [`Self::active_subsystems`].
    pub const fn has_subsystem(&self, mask: u16) -> bool {
        (self.active_subsystems & mask) == mask
    }

    /// Returns the number of active subsystem bits set in [`Self::active_subsystems`].
    pub const fn active_subsystem_count(&self) -> u32 {
        self.active_subsystems.count_ones()
    }

    /// Returns `true` when [`Self::verdict`] is [`LanHealthVerdict::Ready`].
    pub const fn is_ready(&self) -> bool {
        self.verdict.is_ready()
    }

    /// Returns `true` when [`Self::verdict`] is [`LanHealthVerdict::Degraded`].
    pub const fn is_degraded(&self) -> bool {
        self.verdict.is_degraded()
    }

    /// Returns `true` when [`Self::verdict`] is [`LanHealthVerdict::Faulted`].
    pub const fn is_faulted(&self) -> bool {
        self.verdict.is_faulted()
    }

    /// Computes the deterministic [`LanHealthVerdict`] from this snapshot's fields.
    pub const fn classify_verdict(&self) -> LanHealthVerdict {
        if !self.link_up
            || self.shutting_down
            || self.active_ip.is_none()
            || matches!(self.acd_state, Some(AcdState::Conflicted { .. }))
        {
            return LanHealthVerdict::Faulted;
        }

        let is_link_local_fallback = matches!(self.auto_ip_mode, AutoIpMode::LinkLocalActive(_));
        let ptp_unlocked = self.has_subsystem(LAN_SUBSYSTEM_PTP) && !self.ptp_locked;

        if is_link_local_fallback
            || ptp_unlocked
            || self.acd_conflicts > 0
            || self.acd_retreats > 0
            || self.acl_denied > 0
            || self.malformed_frames > 0
        {
            return LanHealthVerdict::Degraded;
        }

        LanHealthVerdict::Ready
    }
}

impl Default for LanHealthSnapshot {
    fn default() -> Self {
        Self::zero()
    }
}

const fn clamp_u32_to_u16(v: u32) -> u16 {
    if v > u16::MAX as u32 {
        u16::MAX
    } else {
        v as u16
    }
}

const fn beacon_dhcp_lease(assigned_ip: Ipv4Addr) -> Dhcpv4Lease {
    Dhcpv4Lease {
        assigned_ip,
        server_ip: Ipv4Addr::UNSPECIFIED,
        subnet_mask: Ipv4Addr::UNSPECIFIED,
        router: None,
        dns: None,
        lease_secs: 0,
        obtained_ms: 0,
        t1_renew_ms: 0,
        t2_rebind_ms: 0,
        expires_ms: 0,
    }
}

const fn encode_verdict(verdict: LanHealthVerdict) -> u8 {
    match verdict {
        LanHealthVerdict::Ready => 0,
        LanHealthVerdict::Degraded => 1,
        LanHealthVerdict::Faulted => 2,
    }
}

const fn decode_verdict(raw: u8) -> Option<LanHealthVerdict> {
    match raw {
        0 => Some(LanHealthVerdict::Ready),
        1 => Some(LanHealthVerdict::Degraded),
        2 => Some(LanHealthVerdict::Faulted),
        _ => None,
    }
}

const fn encode_auto_ip_mode(mode: AutoIpMode) -> u8 {
    match mode {
        AutoIpMode::LinkDown => 0,
        AutoIpMode::DhcpDiscovering => 1,
        AutoIpMode::DhcpBound(_) => 2,
        AutoIpMode::LinkLocalProbing => 3,
        AutoIpMode::LinkLocalActive(_) => 4,
    }
}

const fn decode_auto_ip_mode(raw: u8, active_ip: Ipv4Addr) -> Option<AutoIpMode> {
    match raw {
        0 => Some(AutoIpMode::LinkDown),
        1 => Some(AutoIpMode::DhcpDiscovering),
        2 => Some(AutoIpMode::DhcpBound(beacon_dhcp_lease(active_ip))),
        3 => Some(AutoIpMode::LinkLocalProbing),
        4 => Some(AutoIpMode::LinkLocalActive(active_ip)),
        _ => None,
    }
}

const fn auto_ip_mode_str(mode: AutoIpMode) -> &'static str {
    match mode {
        AutoIpMode::LinkDown => "link_down",
        AutoIpMode::DhcpDiscovering => "dhcp_discovering",
        AutoIpMode::DhcpBound(_) => "dhcp_bound",
        AutoIpMode::LinkLocalProbing => "link_local_probing",
        AutoIpMode::LinkLocalActive(_) => "link_local_active",
    }
}

const fn acd_state_str(state: AcdState) -> &'static str {
    match state {
        AcdState::Idle => "idle",
        AcdState::Probing { .. } => "probing",
        AcdState::Announcing { .. } => "announcing",
        AcdState::Active => "active",
        AcdState::Conflicted { .. } => "conflicted",
    }
}

/// Divides `n` by `10` using only 32-bit division and constant shifts so 32-bit targets emit no
/// 64-bit division helpers (`__udivdi3` / `__umoddi3`).
const fn div_rem_u64_by_10(n: u64) -> (u64, u8) {
    let hi = (n >> 32) as u32;
    let lo = n as u32;

    let w3 = hi >> 16;
    let w2 = hi & 0xFFFF;
    let w1 = lo >> 16;
    let w0 = lo & 0xFFFF;

    let q3 = w3 / 10;
    let r3 = w3 % 10;

    let n2 = (r3 << 16) | w2;
    let q2 = n2 / 10;
    let r2 = n2 % 10;

    let n1 = (r2 << 16) | w1;
    let q1 = n1 / 10;
    let r1 = n1 % 10;

    let n0 = (r1 << 16) | w0;
    let q0 = n0 / 10;
    let r0 = n0 % 10;

    let q_hi = (q3 << 16) | q2;
    let q_lo = (q1 << 16) | q0;
    let q = ((q_hi as u64) << 32) | (q_lo as u64);
    (q, r0 as u8)
}

/// Decoded payload of a 64-byte little-endian `"NLH1"` LAN health UDP beacon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanHealthBeacon {
    /// Monotonic timestamp in milliseconds when the snapshot was captured.
    pub captured_ms: u64,
    /// Overall deterministic health verdict.
    pub verdict: LanHealthVerdict,
    /// Bitmask of active `LAN_SUBSYSTEM_*` flags installed on the stack.
    pub active_subsystems: u16,
    /// `true` when the link carrier is currently up.
    pub link_up: bool,
    /// `true` when graceful shutdown has been initiated on the stack.
    pub shutting_down: bool,
    /// Active IPv4 address assigned to the stack, if any.
    pub active_ip: Option<Ipv4Addr>,
    /// IPv4 address manager mode (`DhcpBound` carries a canonical lease populated with
    /// [`Self::active_ip`]).
    pub auto_ip_mode: AutoIpMode,
    /// `true` when RFC 5227 ACD is currently in [`AcdState::Conflicted`].
    pub acd_conflicted: bool,
    /// Number of active ARP neighbors at `captured_ms`.
    pub arp_neighbors: u16,
    /// Number of active discovered mDNS peers at `captured_ms`.
    pub mdns_peers: u16,
    /// Number of active LLDP neighbors at `captured_ms`.
    pub lldp_neighbors: u16,
    /// Number of joined IGMPv2 multicast groups.
    pub igmp_groups: u16,
    /// Total RFC 5227 address conflicts detected (clamped to `u16::MAX`).
    pub acd_conflicts: u16,
    /// Total RFC 5227 conflict retreats recorded (clamped to `u16::MAX`).
    pub acd_retreats: u16,
    /// Total frames denied by the installed ACL filter (clamped to `u16::MAX`).
    pub acl_denied: u16,
    /// Total malformed frames recorded across subsystems (clamped to `u16::MAX`).
    pub malformed_frames: u16,
    /// Total Wake-on-LAN magic packets matched (clamped to `u16::MAX`).
    pub wol_wakes_matched: u16,
    /// `true` when a PTPv2 client is installed and locked at `captured_ms`.
    pub ptp_locked: bool,
    /// Latest instantaneous PTPv2 `offsetFromMaster` in nanoseconds, if present.
    pub ptp_offset_ns: Option<i64>,
    /// Latest instantaneous PTPv2 `meanPathDelay` in nanoseconds, if present.
    pub ptp_mean_path_delay_ns: Option<i64>,
    /// Total PTPv2 clock sample updates recorded.
    pub ptp_clock_updates: u32,
}

impl LanHealthBeacon {
    /// Returns a zeroed faulted health beacon usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            captured_ms: 0,
            verdict: LanHealthVerdict::Faulted,
            active_subsystems: 0,
            link_up: false,
            shutting_down: false,
            active_ip: None,
            auto_ip_mode: AutoIpMode::LinkDown,
            acd_conflicted: false,
            arp_neighbors: 0,
            mdns_peers: 0,
            lldp_neighbors: 0,
            igmp_groups: 0,
            acd_conflicts: 0,
            acd_retreats: 0,
            acl_denied: 0,
            malformed_frames: 0,
            wol_wakes_matched: 0,
            ptp_locked: false,
            ptp_offset_ns: None,
            ptp_mean_path_delay_ns: None,
            ptp_clock_updates: 0,
        }
    }

    /// Projects a full [`LanHealthSnapshot`] into its compact wire-level [`LanHealthBeacon`]
    /// representation using saturating `u32 -> u16` clamps.
    pub const fn from_snapshot(snap: &LanHealthSnapshot) -> Self {
        let ip_or_zero = match snap.active_ip {
            Some(ip) => ip,
            None => Ipv4Addr::UNSPECIFIED,
        };
        let auto_ip_mode = match snap.auto_ip_mode {
            AutoIpMode::LinkDown => AutoIpMode::LinkDown,
            AutoIpMode::DhcpDiscovering => AutoIpMode::DhcpDiscovering,
            AutoIpMode::DhcpBound(_) => AutoIpMode::DhcpBound(beacon_dhcp_lease(ip_or_zero)),
            AutoIpMode::LinkLocalProbing => AutoIpMode::LinkLocalProbing,
            AutoIpMode::LinkLocalActive(_) => AutoIpMode::LinkLocalActive(ip_or_zero),
        };
        Self {
            captured_ms: snap.captured_ms,
            verdict: snap.verdict,
            active_subsystems: snap.active_subsystems,
            link_up: snap.link_up,
            shutting_down: snap.shutting_down,
            active_ip: snap.active_ip,
            auto_ip_mode,
            acd_conflicted: matches!(snap.acd_state, Some(AcdState::Conflicted { .. })),
            arp_neighbors: snap.arp_neighbors,
            mdns_peers: snap.mdns_peers,
            lldp_neighbors: snap.lldp_neighbors,
            igmp_groups: snap.igmp_groups,
            acd_conflicts: clamp_u32_to_u16(snap.acd_conflicts),
            acd_retreats: clamp_u32_to_u16(snap.acd_retreats),
            acl_denied: clamp_u32_to_u16(snap.acl_denied),
            malformed_frames: clamp_u32_to_u16(snap.malformed_frames),
            wol_wakes_matched: clamp_u32_to_u16(snap.wol_wakes_matched),
            ptp_locked: snap.ptp_locked,
            ptp_offset_ns: snap.ptp_offset_ns,
            ptp_mean_path_delay_ns: snap.ptp_mean_path_delay_ns,
            ptp_clock_updates: snap.ptp_clock_updates,
        }
    }
}

impl Default for LanHealthBeacon {
    fn default() -> Self {
        Self::zero()
    }
}

/// Encodes `snap` into a fixed 64-byte little-endian `"NLH1"` beacon frame with a trailing
/// Castagnoli CRC-32C checksum over `out[0..60]`.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < LAN_HEALTH_BEACON_LEN`, or
/// `Ok(LAN_HEALTH_BEACON_LEN)` on success.
pub fn encode_lan_health_beacon(snap: &LanHealthSnapshot, out: &mut [u8]) -> Result<usize> {
    if out.len() < LAN_HEALTH_BEACON_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }

    let b = LanHealthBeacon::from_snapshot(snap);

    let mut flags: u8 = 0;
    if b.link_up {
        flags |= LAN_HEALTH_FLAG_LINK_UP;
    }
    if b.shutting_down {
        flags |= LAN_HEALTH_FLAG_SHUTTING_DOWN;
    }
    if b.ptp_locked {
        flags |= LAN_HEALTH_FLAG_PTP_LOCKED;
    }
    if b.active_ip.is_some() {
        flags |= LAN_HEALTH_FLAG_HAS_ACTIVE_IP;
    }
    if b.ptp_offset_ns.is_some() {
        flags |= LAN_HEALTH_FLAG_HAS_PTP_OFFSET;
    }
    if b.ptp_mean_path_delay_ns.is_some() {
        flags |= LAN_HEALTH_FLAG_HAS_PTP_DELAY;
    }
    if b.acd_conflicted {
        flags |= LAN_HEALTH_FLAG_ACD_CONFLICTED;
    }

    let ip_bytes = b.active_ip.map_or([0u8; 4], Ipv4Addr::octets);
    let ptp_offset = b.ptp_offset_ns.unwrap_or(0);
    let ptp_delay = b.ptp_mean_path_delay_ns.unwrap_or(0);

    out[0..4].copy_from_slice(&LAN_HEALTH_BEACON_MAGIC);
    out[4] = LAN_HEALTH_BEACON_VERSION;
    out[5] = encode_verdict(b.verdict);
    out[6] = flags;
    out[7] = encode_auto_ip_mode(b.auto_ip_mode);
    out[8..10].copy_from_slice(&b.active_subsystems.to_le_bytes());
    out[10..14].copy_from_slice(&ip_bytes);
    out[14..16].copy_from_slice(&b.arp_neighbors.to_le_bytes());
    out[16..18].copy_from_slice(&b.mdns_peers.to_le_bytes());
    out[18..20].copy_from_slice(&b.lldp_neighbors.to_le_bytes());
    out[20..22].copy_from_slice(&b.igmp_groups.to_le_bytes());
    out[22..24].copy_from_slice(&b.acd_conflicts.to_le_bytes());
    out[24..26].copy_from_slice(&b.acd_retreats.to_le_bytes());
    out[26..28].copy_from_slice(&b.acl_denied.to_le_bytes());
    out[28..30].copy_from_slice(&b.malformed_frames.to_le_bytes());
    out[30..32].copy_from_slice(&b.wol_wakes_matched.to_le_bytes());
    out[32..36].copy_from_slice(&b.ptp_clock_updates.to_le_bytes());
    out[36..44].copy_from_slice(&b.captured_ms.to_le_bytes());
    out[44..52].copy_from_slice(&ptp_offset.to_le_bytes());
    out[52..60].copy_from_slice(&ptp_delay.to_le_bytes());

    let checksum = crc32c(&out[..60]);
    out[60..64].copy_from_slice(&checksum.to_le_bytes());
    Ok(LAN_HEALTH_BEACON_LEN)
}

/// Decodes and validates an untrusted 64-byte `"NLH1"` LAN health beacon frame fail-closed.
///
/// Returns `Err(Status::BUFFER_TOO_SMALL)` when `bytes.len() < LAN_HEALTH_BEACON_LEN`, and
/// `Err(Status::INVALID_ARGUMENT)` when trailing bytes exist or any magic, version, CRC-32C,
/// verdict, flag, mode, or absent-field zero invariant check fails.
pub fn decode_lan_health_beacon(bytes: &[u8]) -> Result<LanHealthBeacon> {
    if bytes.len() < LAN_HEALTH_BEACON_LEN {
        return Err(Status::BUFFER_TOO_SMALL);
    }
    if bytes.len() != LAN_HEALTH_BEACON_LEN {
        return Err(Status::INVALID_ARGUMENT);
    }
    if bytes[0..4] != LAN_HEALTH_BEACON_MAGIC || bytes[4] != LAN_HEALTH_BEACON_VERSION {
        return Err(Status::INVALID_ARGUMENT);
    }

    let stored_crc = u32::from_le_bytes([bytes[60], bytes[61], bytes[62], bytes[63]]);
    if stored_crc != crc32c(&bytes[..60]) {
        return Err(Status::INVALID_ARGUMENT);
    }

    let verdict = decode_verdict(bytes[5]).ok_or(Status::INVALID_ARGUMENT)?;
    let flags = bytes[6];
    if (flags & !LAN_HEALTH_FLAGS_DEFINED_MASK) != 0 {
        return Err(Status::INVALID_ARGUMENT);
    }

    let has_active_ip = (flags & LAN_HEALTH_FLAG_HAS_ACTIVE_IP) != 0;
    let ip_bytes = [bytes[10], bytes[11], bytes[12], bytes[13]];
    let active_ip = if has_active_ip {
        Some(Ipv4Addr::new(
            ip_bytes[0],
            ip_bytes[1],
            ip_bytes[2],
            ip_bytes[3],
        ))
    } else if ip_bytes != [0, 0, 0, 0] {
        return Err(Status::INVALID_ARGUMENT);
    } else {
        None
    };
    let ip_or_zero = active_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
    let auto_ip_mode = decode_auto_ip_mode(bytes[7], ip_or_zero).ok_or(Status::INVALID_ARGUMENT)?;

    let raw_ptp_offset = i64::from_le_bytes([
        bytes[44], bytes[45], bytes[46], bytes[47], bytes[48], bytes[49], bytes[50], bytes[51],
    ]);
    let has_ptp_offset = (flags & LAN_HEALTH_FLAG_HAS_PTP_OFFSET) != 0;
    let ptp_offset_ns = if has_ptp_offset {
        Some(raw_ptp_offset)
    } else if raw_ptp_offset != 0 {
        return Err(Status::INVALID_ARGUMENT);
    } else {
        None
    };

    let raw_ptp_delay = i64::from_le_bytes([
        bytes[52], bytes[53], bytes[54], bytes[55], bytes[56], bytes[57], bytes[58], bytes[59],
    ]);
    let has_ptp_delay = (flags & LAN_HEALTH_FLAG_HAS_PTP_DELAY) != 0;
    let ptp_mean_path_delay_ns = if has_ptp_delay {
        Some(raw_ptp_delay)
    } else if raw_ptp_delay != 0 {
        return Err(Status::INVALID_ARGUMENT);
    } else {
        None
    };

    Ok(LanHealthBeacon {
        captured_ms: u64::from_le_bytes([
            bytes[36], bytes[37], bytes[38], bytes[39], bytes[40], bytes[41], bytes[42], bytes[43],
        ]),
        verdict,
        active_subsystems: u16::from_le_bytes([bytes[8], bytes[9]]),
        link_up: (flags & LAN_HEALTH_FLAG_LINK_UP) != 0,
        shutting_down: (flags & LAN_HEALTH_FLAG_SHUTTING_DOWN) != 0,
        active_ip,
        auto_ip_mode,
        acd_conflicted: (flags & LAN_HEALTH_FLAG_ACD_CONFLICTED) != 0,
        arp_neighbors: u16::from_le_bytes([bytes[14], bytes[15]]),
        mdns_peers: u16::from_le_bytes([bytes[16], bytes[17]]),
        lldp_neighbors: u16::from_le_bytes([bytes[18], bytes[19]]),
        igmp_groups: u16::from_le_bytes([bytes[20], bytes[21]]),
        acd_conflicts: u16::from_le_bytes([bytes[22], bytes[23]]),
        acd_retreats: u16::from_le_bytes([bytes[24], bytes[25]]),
        acl_denied: u16::from_le_bytes([bytes[26], bytes[27]]),
        malformed_frames: u16::from_le_bytes([bytes[28], bytes[29]]),
        wol_wakes_matched: u16::from_le_bytes([bytes[30], bytes[31]]),
        ptp_locked: (flags & LAN_HEALTH_FLAG_PTP_LOCKED) != 0,
        ptp_offset_ns,
        ptp_mean_path_delay_ns,
        ptp_clock_updates: u32::from_le_bytes([bytes[32], bytes[33], bytes[34], bytes[35]]),
    })
}

struct JsonBuf<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> JsonBuf<'a> {
    const fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    const fn len(&self) -> usize {
        self.pos
    }

    fn push_byte(&mut self, b: u8) -> Result<()> {
        if self.pos >= self.buf.len() {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        self.buf[self.pos] = b;
        self.pos += 1;
        Ok(())
    }

    fn push_bytes(&mut self, s: &[u8]) -> Result<()> {
        let end = self
            .pos
            .checked_add(s.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?;
        if end > self.buf.len() {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        self.buf[self.pos..end].copy_from_slice(s);
        self.pos = end;
        Ok(())
    }

    fn push_bool(&mut self, v: bool) -> Result<()> {
        if v {
            self.push_bytes(b"true")
        } else {
            self.push_bytes(b"false")
        }
    }

    fn push_u32(&mut self, mut v: u32) -> Result<()> {
        if v == 0 {
            return self.push_byte(b'0');
        }
        let mut digits = [0u8; 10];
        let mut i = digits.len();
        while v > 0 {
            i -= 1;
            digits[i] = b'0' + (v % 10) as u8;
            v /= 10;
        }
        self.push_bytes(&digits[i..])
    }

    fn push_u64(&mut self, mut v: u64) -> Result<()> {
        if v == 0 {
            return self.push_byte(b'0');
        }
        let mut digits = [0u8; 20];
        let mut i = digits.len();
        while v > 0 {
            let (q, r) = div_rem_u64_by_10(v);
            i -= 1;
            digits[i] = b'0' + r;
            v = q;
        }
        self.push_bytes(&digits[i..])
    }

    fn push_i64(&mut self, v: i64) -> Result<()> {
        if v < 0 {
            self.push_byte(b'-')?;
        }
        self.push_u64(v.unsigned_abs())
    }

    fn push_ipv4_opt(&mut self, ip: Option<Ipv4Addr>) -> Result<()> {
        match ip {
            Some(addr) => {
                let o = addr.octets();
                self.push_byte(b'"')?;
                self.push_u32(u32::from(o[0]))?;
                self.push_byte(b'.')?;
                self.push_u32(u32::from(o[1]))?;
                self.push_byte(b'.')?;
                self.push_u32(u32::from(o[2]))?;
                self.push_byte(b'.')?;
                self.push_u32(u32::from(o[3]))?;
                self.push_byte(b'"')
            }
            None => self.push_bytes(b"null"),
        }
    }

    fn push_opt_i64(&mut self, v: Option<i64>) -> Result<()> {
        match v {
            Some(n) => self.push_i64(n),
            None => self.push_bytes(b"null"),
        }
    }

    fn push_str_quoted(&mut self, s: &str) -> Result<()> {
        self.push_byte(b'"')?;
        self.push_bytes(s.as_bytes())?;
        self.push_byte(b'"')
    }
}

/// Serializes `snap` into a deterministic compact `/v1/net/health` JSON object inside `out`
/// without heap allocation, `core::fmt`, floating-point math, or 64-bit division.
///
/// Returns the number of UTF-8 JSON bytes written on success, or `Err(Status::BUFFER_TOO_SMALL)`
/// if `out` cannot hold the entire object. A buffer of [`LAN_HEALTH_JSON_MAX_LEN`] bytes always
/// suffices.
pub fn write_lan_health_json(snap: &LanHealthSnapshot, out: &mut [u8]) -> Result<usize> {
    let mut w = JsonBuf::new(out);
    w.push_bytes(b"{\"verdict\":")?;
    w.push_str_quoted(snap.verdict.as_str())?;
    w.push_bytes(b",\"captured_ms\":")?;
    w.push_u64(snap.captured_ms)?;
    w.push_bytes(b",\"active_subsystems\":")?;
    w.push_u32(u32::from(snap.active_subsystems))?;
    w.push_bytes(b",\"active_subsystem_count\":")?;
    w.push_u32(snap.active_subsystem_count())?;
    w.push_bytes(b",\"link_up\":")?;
    w.push_bool(snap.link_up)?;
    w.push_bytes(b",\"shutting_down\":")?;
    w.push_bool(snap.shutting_down)?;
    w.push_bytes(b",\"active_ip\":")?;
    w.push_ipv4_opt(snap.active_ip)?;
    w.push_bytes(b",\"auto_ip_mode\":")?;
    w.push_str_quoted(auto_ip_mode_str(snap.auto_ip_mode))?;
    w.push_bytes(b",\"arp_neighbors\":")?;
    w.push_u32(u32::from(snap.arp_neighbors))?;
    w.push_bytes(b",\"mdns_peers\":")?;
    w.push_u32(u32::from(snap.mdns_peers))?;
    w.push_bytes(b",\"lldp_neighbors\":")?;
    w.push_u32(u32::from(snap.lldp_neighbors))?;
    w.push_bytes(b",\"igmp_groups\":")?;
    w.push_u32(u32::from(snap.igmp_groups))?;
    w.push_bytes(b",\"acd_state\":")?;
    match snap.acd_state {
        Some(state) => w.push_str_quoted(acd_state_str(state))?,
        None => w.push_bytes(b"null")?,
    }
    w.push_bytes(b",\"acd_conflicts\":")?;
    w.push_u32(snap.acd_conflicts)?;
    w.push_bytes(b",\"acd_retreats\":")?;
    w.push_u32(snap.acd_retreats)?;
    w.push_bytes(b",\"acl_denied\":")?;
    w.push_u32(snap.acl_denied)?;
    w.push_bytes(b",\"malformed_frames\":")?;
    w.push_u32(snap.malformed_frames)?;
    w.push_bytes(b",\"arp_replies_sent\":")?;
    w.push_u32(snap.arp_replies_sent)?;
    w.push_bytes(b",\"icmp_echo_replies_sent\":")?;
    w.push_u32(snap.icmp_echo_replies_sent)?;
    w.push_bytes(b",\"sntp_replies_sent\":")?;
    w.push_u32(snap.sntp_replies_sent)?;
    w.push_bytes(b",\"beacon_tx_frames\":")?;
    w.push_u32(snap.beacon_tx_frames)?;
    w.push_bytes(b",\"beacon_rx_accepted\":")?;
    w.push_u32(snap.beacon_rx_accepted)?;
    w.push_bytes(b",\"wol_wakes_matched\":")?;
    w.push_u32(snap.wol_wakes_matched)?;
    w.push_bytes(b",\"ptp_locked\":")?;
    w.push_bool(snap.ptp_locked)?;
    w.push_bytes(b",\"ptp_offset_ns\":")?;
    w.push_opt_i64(snap.ptp_offset_ns)?;
    w.push_bytes(b",\"ptp_mean_path_delay_ns\":")?;
    w.push_opt_i64(snap.ptp_mean_path_delay_ns)?;
    w.push_bytes(b",\"ptp_smoothed_offset_ns\":")?;
    w.push_opt_i64(snap.ptp_smoothed_offset_ns)?;
    w.push_bytes(b",\"ptp_clock_updates\":")?;
    w.push_u32(snap.ptp_clock_updates)?;
    w.push_byte(b'}')?;
    Ok(w.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MacAddr;
    use crate::lan_stack::LanServiceStack;
    use crate::mdns::MdnsServiceConfig;
    use crate::udp_beacon::{UdpBroadcastBeacon, UdpBroadcastBeaconRx};

    const SAMPLE_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const SAMPLE_LEASE: Dhcpv4Lease = Dhcpv4Lease {
        assigned_ip: SAMPLE_IP,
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

    const fn ready_baseline() -> LanHealthSnapshot {
        let mut s = LanHealthSnapshot::zero();
        s.captured_ms = 2_000;
        s.active_subsystems =
            LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_ARP | LAN_SUBSYSTEM_ICMP | LAN_SUBSYSTEM_MDNS;
        s.link_up = true;
        s.active_ip = Some(SAMPLE_IP);
        s.auto_ip_mode = AutoIpMode::DhcpBound(SAMPLE_LEASE);
        s.verdict = s.classify_verdict();
        s
    }

    #[test]
    fn const_zero_default_and_verdict_helpers() {
        const ZERO: LanHealthSnapshot = LanHealthSnapshot::zero();
        const BASELINE: LanHealthSnapshot = ready_baseline();
        const ZERO_VERDICT: LanHealthVerdict = ZERO.classify_verdict();
        const BASELINE_VERDICT: LanHealthVerdict = BASELINE.classify_verdict();

        let zero = ZERO;
        assert_eq!(zero, LanHealthSnapshot::default());
        assert_eq!(zero.captured_ms, 0);
        assert_eq!(zero.verdict, LanHealthVerdict::Faulted);
        assert_eq!(ZERO_VERDICT, LanHealthVerdict::Faulted);
        assert!(zero.is_faulted());
        assert!(!zero.is_degraded());
        assert!(!zero.is_ready());
        assert_eq!(zero.active_subsystems, 0);
        assert_eq!(zero.active_subsystem_count(), 0);
        assert!(!zero.has_subsystem(LAN_SUBSYSTEM_AUTO_IP));
        assert_eq!(zero.auto_ip_mode, AutoIpMode::LinkDown);
        assert_eq!(zero.active_ip, None);

        let base = BASELINE;
        assert_eq!(BASELINE_VERDICT, LanHealthVerdict::Ready);
        assert!(base.is_ready());
        assert!(!base.is_degraded());
        assert!(!base.is_faulted());
        assert_eq!(base.active_subsystem_count(), 4);
        assert!(base.has_subsystem(LAN_SUBSYSTEM_AUTO_IP | LAN_SUBSYSTEM_MDNS));
        assert!(!base.has_subsystem(LAN_SUBSYSTEM_PTP));

        assert_eq!(LanHealthVerdict::default(), LanHealthVerdict::Faulted);
        assert!(LanHealthVerdict::Ready.is_ready());
        assert!(!LanHealthVerdict::Ready.is_degraded());
        assert!(!LanHealthVerdict::Ready.is_faulted());
        assert_eq!(
            LanHealthVerdict::Ready.to_device_health(),
            DeviceHealth::Healthy
        );

        assert!(LanHealthVerdict::Degraded.is_degraded());
        assert!(!LanHealthVerdict::Degraded.is_ready());
        assert!(!LanHealthVerdict::Degraded.is_faulted());
        assert_eq!(
            LanHealthVerdict::Degraded.to_device_health(),
            DeviceHealth::Degraded
        );

        assert!(LanHealthVerdict::Faulted.is_faulted());
        assert!(!LanHealthVerdict::Faulted.is_ready());
        assert!(!LanHealthVerdict::Faulted.is_degraded());
        assert_eq!(
            LanHealthVerdict::Faulted.to_device_health(),
            DeviceHealth::Faulted
        );
    }

    #[test]
    fn classify_verdict_covers_every_faulted_and_degraded_condition() {
        let base = ready_baseline();
        assert_eq!(base.classify_verdict(), LanHealthVerdict::Ready);

        // Faulted conditions.
        let mut s = base;
        s.link_up = false;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Faulted);

        let mut s = base;
        s.shutting_down = true;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Faulted);

        let mut s = base;
        s.active_ip = None;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Faulted);

        let mut s = base;
        s.acd_state = Some(AcdState::Conflicted {
            peer_mac: MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]),
        });
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Faulted);

        // Degraded conditions.
        let mut s = base;
        let ll_ip = Ipv4Addr::new(169, 254, 12, 34);
        s.active_ip = Some(ll_ip);
        s.auto_ip_mode = AutoIpMode::LinkLocalActive(ll_ip);
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);

        let mut s = base;
        s.active_subsystems |= LAN_SUBSYSTEM_PTP;
        s.ptp_locked = false;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);
        s.ptp_locked = true;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Ready);

        let mut s = base;
        s.acd_conflicts = 1;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);

        let mut s = base;
        s.acd_retreats = 1;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);

        let mut s = base;
        s.acl_denied = 1;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);

        let mut s = base;
        s.malformed_frames = 1;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Degraded);

        // Faulted takes precedence over Degraded.
        s.shutting_down = true;
        assert_eq!(s.classify_verdict(), LanHealthVerdict::Faulted);
    }

    #[test]
    fn subsystem_bitmask_constants_are_distinct_single_bits() {
        let bits = [
            LAN_SUBSYSTEM_AUTO_IP,
            LAN_SUBSYSTEM_ARP,
            LAN_SUBSYSTEM_ICMP,
            LAN_SUBSYSTEM_MDNS,
            LAN_SUBSYSTEM_SNTP,
            LAN_SUBSYSTEM_PTP,
            LAN_SUBSYSTEM_IGMP,
            LAN_SUBSYSTEM_LLDP_TX,
            LAN_SUBSYSTEM_LLDP_RX,
            LAN_SUBSYSTEM_ACD,
            LAN_SUBSYSTEM_ACL,
            LAN_SUBSYSTEM_BEACON_TX,
            LAN_SUBSYSTEM_BEACON_RX,
            LAN_SUBSYSTEM_WOL,
            LAN_SUBSYSTEM_HEALTH_PEERS,
            LAN_SUBSYSTEM_UDP_DIAG,
        ];
        let mut combined = 0u16;
        for (idx, bit) in bits.into_iter().enumerate() {
            assert_eq!(bit, 1u16 << idx);
            assert_eq!(combined & bit, 0);
            combined |= bit;
        }
        assert_eq!(combined.count_ones(), 16);
        assert_eq!(combined, u16::MAX);
    }

    fn resign_beacon_crc(frame: &mut [u8; LAN_HEALTH_BEACON_LEN]) {
        let crc = crc32c(&frame[..60]);
        frame[60..64].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn beacon_encode_decode_roundtrip_and_clamping() {
        const ZERO_BEACON: LanHealthBeacon = LanHealthBeacon::zero();
        const BASELINE: LanHealthSnapshot = ready_baseline();
        const BASELINE_BEACON: LanHealthBeacon = LanHealthBeacon::from_snapshot(&BASELINE);

        assert_eq!(ZERO_BEACON, LanHealthBeacon::default());
        assert_eq!(BASELINE_BEACON.verdict, LanHealthVerdict::Ready);
        assert_eq!(BASELINE_BEACON.active_ip, Some(SAMPLE_IP));

        // 1. Zeroed / Faulted snapshot.
        let mut buf = [0xAAu8; LAN_HEALTH_BEACON_LEN + 8];
        let zero_snap = LanHealthSnapshot::zero();
        assert_eq!(
            encode_lan_health_beacon(&zero_snap, &mut buf[..0]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            encode_lan_health_beacon(&zero_snap, &mut buf[..LAN_HEALTH_BEACON_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let n = encode_lan_health_beacon(&zero_snap, &mut buf).unwrap();
        assert_eq!(n, LAN_HEALTH_BEACON_LEN);
        assert_eq!(&buf[0..4], &LAN_HEALTH_BEACON_MAGIC);
        assert_eq!(buf[4], LAN_HEALTH_BEACON_VERSION);
        assert_eq!(buf[5], 2); // Faulted
        assert_eq!(buf[6], 0); // no flags set
        assert_eq!(buf[7], 0); // LinkDown
        assert_eq!(&buf[60..64], &crc32c(&buf[..60]).to_le_bytes());
        assert_eq!(
            decode_lan_health_beacon(&buf[..n]).unwrap(),
            LanHealthBeacon::from_snapshot(&zero_snap)
        );

        // 2. Ready snapshot with DhcpBound + PTP lock + negative offset.
        let mut ready = ready_baseline();
        ready.active_subsystems |= LAN_SUBSYSTEM_PTP;
        ready.arp_neighbors = 12;
        ready.mdns_peers = 5;
        ready.lldp_neighbors = 2;
        ready.igmp_groups = 3;
        ready.ptp_locked = true;
        ready.ptp_offset_ns = Some(-42_500);
        ready.ptp_mean_path_delay_ns = Some(9_125);
        ready.ptp_clock_updates = 1_234_567;
        ready.verdict = ready.classify_verdict();
        assert_eq!(ready.verdict, LanHealthVerdict::Ready);

        let mut frame = [0u8; LAN_HEALTH_BEACON_LEN];
        assert_eq!(
            encode_lan_health_beacon(&ready, &mut frame).unwrap(),
            LAN_HEALTH_BEACON_LEN
        );
        let decoded_ready = decode_lan_health_beacon(&frame).unwrap();
        assert_eq!(decoded_ready, LanHealthBeacon::from_snapshot(&ready));
        assert_eq!(decoded_ready.verdict, LanHealthVerdict::Ready);
        assert!(decoded_ready.link_up);
        assert!(!decoded_ready.shutting_down);
        assert!(decoded_ready.ptp_locked);
        assert!(!decoded_ready.acd_conflicted);
        assert_eq!(decoded_ready.active_ip, Some(SAMPLE_IP));
        assert_eq!(decoded_ready.ptp_offset_ns, Some(-42_500));
        assert_eq!(decoded_ready.ptp_mean_path_delay_ns, Some(9_125));
        assert_eq!(decoded_ready.ptp_clock_updates, 1_234_567);

        // 3. Degraded snapshot with LinkLocalActive, i64::MIN / i64::MAX, u64::MAX, and u32 -> u16 clamp.
        let ll_ip = Ipv4Addr::new(169, 254, 77, 88);
        let mut degraded = LanHealthSnapshot::zero();
        degraded.captured_ms = u64::MAX;
        degraded.active_subsystems = 0x3FFF;
        degraded.link_up = true;
        degraded.active_ip = Some(ll_ip);
        degraded.auto_ip_mode = AutoIpMode::LinkLocalActive(ll_ip);
        degraded.acd_conflicts = u32::MAX;
        degraded.acd_retreats = 100_000;
        degraded.acl_denied = 70_000;
        degraded.malformed_frames = u32::MAX;
        degraded.wol_wakes_matched = 65_536;
        degraded.ptp_offset_ns = Some(i64::MIN);
        degraded.ptp_mean_path_delay_ns = Some(i64::MAX);
        degraded.ptp_clock_updates = u32::MAX;
        degraded.verdict = degraded.classify_verdict();
        assert_eq!(degraded.verdict, LanHealthVerdict::Degraded);

        encode_lan_health_beacon(&degraded, &mut frame).unwrap();
        let decoded_deg = decode_lan_health_beacon(&frame).unwrap();
        assert_eq!(decoded_deg, LanHealthBeacon::from_snapshot(&degraded));
        assert_eq!(decoded_deg.captured_ms, u64::MAX);
        assert_eq!(decoded_deg.auto_ip_mode, AutoIpMode::LinkLocalActive(ll_ip));
        assert_eq!(decoded_deg.acd_conflicts, u16::MAX);
        assert_eq!(decoded_deg.acd_retreats, u16::MAX);
        assert_eq!(decoded_deg.acl_denied, u16::MAX);
        assert_eq!(decoded_deg.malformed_frames, u16::MAX);
        assert_eq!(decoded_deg.wol_wakes_matched, u16::MAX);
        assert_eq!(decoded_deg.ptp_clock_updates, u32::MAX);
        assert_eq!(decoded_deg.ptp_offset_ns, Some(i64::MIN));
        assert_eq!(decoded_deg.ptp_mean_path_delay_ns, Some(i64::MAX));

        // 4. Faulted snapshot with shutting_down + ACD Conflicted + DhcpDiscovering / LinkLocalProbing.
        for mode in [AutoIpMode::DhcpDiscovering, AutoIpMode::LinkLocalProbing] {
            let mut faulted = LanHealthSnapshot::zero();
            faulted.link_up = true;
            faulted.shutting_down = true;
            faulted.auto_ip_mode = mode;
            faulted.acd_state = Some(AcdState::Conflicted {
                peer_mac: MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]),
            });
            faulted.verdict = faulted.classify_verdict();
            assert_eq!(faulted.verdict, LanHealthVerdict::Faulted);

            encode_lan_health_beacon(&faulted, &mut frame).unwrap();
            let decoded_fault = decode_lan_health_beacon(&frame).unwrap();
            assert_eq!(decoded_fault, LanHealthBeacon::from_snapshot(&faulted));
            assert!(decoded_fault.shutting_down);
            assert!(decoded_fault.acd_conflicted);
            assert_eq!(decoded_fault.auto_ip_mode, mode);
            assert_eq!(decoded_fault.active_ip, None);
        }
    }

    #[test]
    fn beacon_decode_fail_closed_rejects_invalid_frames() {
        let mut valid = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&ready_baseline(), &mut valid).unwrap();

        // Short buffers -> BUFFER_TOO_SMALL.
        assert_eq!(decode_lan_health_beacon(&[]), Err(Status::BUFFER_TOO_SMALL));
        assert_eq!(
            decode_lan_health_beacon(&valid[..LAN_HEALTH_BEACON_LEN - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );

        // Trailing bytes -> INVALID_ARGUMENT.
        let mut oversized = [0u8; LAN_HEALTH_BEACON_LEN + 1];
        oversized[..LAN_HEALTH_BEACON_LEN].copy_from_slice(&valid);
        assert_eq!(
            decode_lan_health_beacon(&oversized),
            Err(Status::INVALID_ARGUMENT)
        );

        // Single-bit flip in any payload or CRC byte fails CRC validation.
        for byte_idx in 0..LAN_HEALTH_BEACON_LEN {
            let mut corrupted = valid;
            corrupted[byte_idx] ^= 0x01;
            assert_eq!(
                decode_lan_health_beacon(&corrupted),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Flipped magic even with recomputed CRC.
        let mut bad_magic = valid;
        bad_magic[3] = b'2';
        resign_beacon_crc(&mut bad_magic);
        assert_eq!(
            decode_lan_health_beacon(&bad_magic),
            Err(Status::INVALID_ARGUMENT)
        );

        // Bad version even with recomputed CRC.
        for ver in [0u8, 2u8, 255u8] {
            let mut bad_ver = valid;
            bad_ver[4] = ver;
            resign_beacon_crc(&mut bad_ver);
            assert_eq!(
                decode_lan_health_beacon(&bad_ver),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Invalid verdict byte with recomputed CRC.
        for verdict in [3u8, 255u8] {
            let mut bad_verdict = valid;
            bad_verdict[5] = verdict;
            resign_beacon_crc(&mut bad_verdict);
            assert_eq!(
                decode_lan_health_beacon(&bad_verdict),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Reserved flag bit 7 set with recomputed CRC.
        let mut bad_flag = valid;
        bad_flag[6] |= 1 << 7;
        resign_beacon_crc(&mut bad_flag);
        assert_eq!(
            decode_lan_health_beacon(&bad_flag),
            Err(Status::INVALID_ARGUMENT)
        );

        // Invalid auto_ip_mode byte with recomputed CRC.
        for mode in [5u8, 255u8] {
            let mut bad_mode = valid;
            bad_mode[7] = mode;
            resign_beacon_crc(&mut bad_mode);
            assert_eq!(
                decode_lan_health_beacon(&bad_mode),
                Err(Status::INVALID_ARGUMENT)
            );
        }

        // Non-zero IP bytes when HAS_ACTIVE_IP == 0 (recomputed CRC).
        let mut bad_ip = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&LanHealthSnapshot::zero(), &mut bad_ip).unwrap();
        bad_ip[10] = 10;
        resign_beacon_crc(&mut bad_ip);
        assert_eq!(
            decode_lan_health_beacon(&bad_ip),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero ptp_offset_ns when HAS_PTP_OFFSET == 0 (recomputed CRC).
        let mut bad_off = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&LanHealthSnapshot::zero(), &mut bad_off).unwrap();
        bad_off[44] = 1;
        resign_beacon_crc(&mut bad_off);
        assert_eq!(
            decode_lan_health_beacon(&bad_off),
            Err(Status::INVALID_ARGUMENT)
        );

        // Non-zero ptp_mean_path_delay_ns when HAS_PTP_DELAY == 0 (recomputed CRC).
        let mut bad_delay = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&LanHealthSnapshot::zero(), &mut bad_delay).unwrap();
        bad_delay[52] = 1;
        resign_beacon_crc(&mut bad_delay);
        assert_eq!(
            decode_lan_health_beacon(&bad_delay),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn beacon_composes_with_udp_broadcast_beacon_64_and_lan_stack() {
        let dev_mac = MacAddr::new([0x02, 0x10, 0x20, 0x30, 0x40, 0x50]);
        let dev_ip = SAMPLE_IP;
        let port = 5_910u16;

        let snap = ready_baseline();
        let mut payload = [0u8; LAN_HEALTH_BEACON_LEN];
        let payload_len = encode_lan_health_beacon(&snap, &mut payload).unwrap();
        assert_eq!(payload_len, LAN_HEALTH_BEACON_LEN);

        // Direct composition with UdpBroadcastBeacon<64> + UdpBroadcastBeaconRx.
        let mut tx: UdpBroadcastBeacon<LAN_HEALTH_BEACON_LEN> =
            UdpBroadcastBeacon::broadcast(dev_mac, dev_ip, port, 1_000);
        tx.set_payload(&payload).unwrap();
        let mut eth_buf = [0u8; 256];
        let eth_len = tx.poll_tx(2_000, &mut eth_buf).unwrap().unwrap();

        let mut rx = UdpBroadcastBeaconRx::new(port).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC);
        let received = rx
            .ingest_ethernet_frame(&eth_buf[..eth_len], 2_005)
            .unwrap();
        assert_eq!(received.src_mac, dev_mac);
        assert_eq!(received.src_ip, dev_ip);
        assert_eq!(received.payload.len(), LAN_HEALTH_BEACON_LEN);
        let decoded = decode_lan_health_beacon(received.payload).unwrap();
        assert_eq!(decoded, LanHealthBeacon::from_snapshot(&snap));

        // Composition via LanServiceStack::update_health_beacon.
        let svc = MdnsServiceConfig::new("node-health", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let mut stack_no_bcn: LanServiceStack<'_, 2, 4> = LanServiceStack::new(dev_mac, svc);
        assert_eq!(
            stack_no_bcn.update_health_beacon(1_000),
            Err(Status::NOT_FOUND)
        );

        let bcn_tx = UdpBroadcastBeacon::broadcast(dev_mac, Ipv4Addr::UNSPECIFIED, port, 1_000);
        let mut stack: LanServiceStack<'_, 2, 4> =
            LanServiceStack::new(dev_mac, svc).with_beacon_tx(bcn_tx);
        assert_eq!(stack.update_health_beacon(1_500), Ok(LAN_HEALTH_BEACON_LEN));
        let stored = stack.beacon_tx().unwrap().payload();
        assert_eq!(stored.len(), LAN_HEALTH_BEACON_LEN);
        assert_eq!(
            decode_lan_health_beacon(stored).unwrap(),
            LanHealthBeacon::from_snapshot(&stack.health_snapshot(1_500))
        );
    }

    #[test]
    fn json_writer_exact_output_bounds_and_no_min_key() {
        let mut buf = [0u8; LAN_HEALTH_JSON_MAX_LEN];

        // 1. Exact output for LanHealthSnapshot::zero().
        let zero = LanHealthSnapshot::zero();
        let zero_len = write_lan_health_json(&zero, &mut buf).unwrap();
        let zero_json = core::str::from_utf8(&buf[..zero_len]).unwrap();
        let expected_zero = concat!(
            "{\"verdict\":\"faulted\",",
            "\"captured_ms\":0,",
            "\"active_subsystems\":0,",
            "\"active_subsystem_count\":0,",
            "\"link_up\":false,",
            "\"shutting_down\":false,",
            "\"active_ip\":null,",
            "\"auto_ip_mode\":\"link_down\",",
            "\"arp_neighbors\":0,",
            "\"mdns_peers\":0,",
            "\"lldp_neighbors\":0,",
            "\"igmp_groups\":0,",
            "\"acd_state\":null,",
            "\"acd_conflicts\":0,",
            "\"acd_retreats\":0,",
            "\"acl_denied\":0,",
            "\"malformed_frames\":0,",
            "\"arp_replies_sent\":0,",
            "\"icmp_echo_replies_sent\":0,",
            "\"sntp_replies_sent\":0,",
            "\"beacon_tx_frames\":0,",
            "\"beacon_rx_accepted\":0,",
            "\"wol_wakes_matched\":0,",
            "\"ptp_locked\":false,",
            "\"ptp_offset_ns\":null,",
            "\"ptp_mean_path_delay_ns\":null,",
            "\"ptp_smoothed_offset_ns\":null,",
            "\"ptp_clock_updates\":0}"
        );
        assert_eq!(zero_json, expected_zero);
        assert!(!zero_json.contains("\"min\""));
        assert!(!zero_json.contains("\"min_"));

        // 2. Exact output for a live Ready snapshot with negative PTP offset.
        let mut live = ready_baseline();
        live.captured_ms = 9_876_543_210;
        live.active_subsystems |= LAN_SUBSYSTEM_PTP | LAN_SUBSYSTEM_ACD;
        live.arp_neighbors = 3;
        live.mdns_peers = 2;
        live.lldp_neighbors = 1;
        live.igmp_groups = 4;
        live.acd_state = Some(AcdState::Active);
        live.arp_replies_sent = 11;
        live.icmp_echo_replies_sent = 22;
        live.sntp_replies_sent = 33;
        live.beacon_tx_frames = 44;
        live.beacon_rx_accepted = 55;
        live.wol_wakes_matched = 66;
        live.ptp_locked = true;
        live.ptp_offset_ns = Some(-12_345);
        live.ptp_mean_path_delay_ns = Some(8_900);
        live.ptp_smoothed_offset_ns = Some(-10_001);
        live.ptp_clock_updates = 77;
        live.verdict = live.classify_verdict();

        let live_len = write_lan_health_json(&live, &mut buf).unwrap();
        let live_json = core::str::from_utf8(&buf[..live_len]).unwrap();
        let expected_live = concat!(
            "{\"verdict\":\"ready\",",
            "\"captured_ms\":9876543210,",
            "\"active_subsystems\":559,",
            "\"active_subsystem_count\":6,",
            "\"link_up\":true,",
            "\"shutting_down\":false,",
            "\"active_ip\":\"192.168.50.42\",",
            "\"auto_ip_mode\":\"dhcp_bound\",",
            "\"arp_neighbors\":3,",
            "\"mdns_peers\":2,",
            "\"lldp_neighbors\":1,",
            "\"igmp_groups\":4,",
            "\"acd_state\":\"active\",",
            "\"acd_conflicts\":0,",
            "\"acd_retreats\":0,",
            "\"acl_denied\":0,",
            "\"malformed_frames\":0,",
            "\"arp_replies_sent\":11,",
            "\"icmp_echo_replies_sent\":22,",
            "\"sntp_replies_sent\":33,",
            "\"beacon_tx_frames\":44,",
            "\"beacon_rx_accepted\":55,",
            "\"wol_wakes_matched\":66,",
            "\"ptp_locked\":true,",
            "\"ptp_offset_ns\":-12345,",
            "\"ptp_mean_path_delay_ns\":8900,",
            "\"ptp_smoothed_offset_ns\":-10001,",
            "\"ptp_clock_updates\":77}"
        );
        assert_eq!(live_json, expected_live);
        assert!(!live_json.contains("\"min\""));
        assert!(!live_json.contains("\"min_"));

        // 3. Buffer-too-small at every truncated boundary 0..live_len, exact fit succeeds.
        for cap in 0..live_len {
            assert_eq!(
                write_lan_health_json(&live, &mut buf[..cap]),
                Err(Status::BUFFER_TOO_SMALL)
            );
        }
        assert_eq!(
            write_lan_health_json(&live, &mut buf[..live_len]),
            Ok(live_len)
        );

        // 4. All AutoIpMode and AcdState variants serialize cleanly.
        let modes = [
            (AutoIpMode::LinkDown, "\"auto_ip_mode\":\"link_down\""),
            (
                AutoIpMode::DhcpDiscovering,
                "\"auto_ip_mode\":\"dhcp_discovering\"",
            ),
            (
                AutoIpMode::DhcpBound(SAMPLE_LEASE),
                "\"auto_ip_mode\":\"dhcp_bound\"",
            ),
            (
                AutoIpMode::LinkLocalProbing,
                "\"auto_ip_mode\":\"link_local_probing\"",
            ),
            (
                AutoIpMode::LinkLocalActive(Ipv4Addr::new(169, 254, 1, 2)),
                "\"auto_ip_mode\":\"link_local_active\"",
            ),
        ];
        for (mode, needle) in modes {
            let mut s = zero;
            s.auto_ip_mode = mode;
            let len = write_lan_health_json(&s, &mut buf).unwrap();
            let text = core::str::from_utf8(&buf[..len]).unwrap();
            assert!(text.contains(needle));
        }

        let acd_states = [
            (None, "\"acd_state\":null"),
            (Some(AcdState::Idle), "\"acd_state\":\"idle\""),
            (
                Some(AcdState::Probing { probes_sent: 1 }),
                "\"acd_state\":\"probing\"",
            ),
            (
                Some(AcdState::Announcing {
                    announcements_sent: 1,
                }),
                "\"acd_state\":\"announcing\"",
            ),
            (Some(AcdState::Active), "\"acd_state\":\"active\""),
            (
                Some(AcdState::Conflicted {
                    peer_mac: MacAddr::ZERO,
                }),
                "\"acd_state\":\"conflicted\"",
            ),
        ];
        for (state, needle) in acd_states {
            let mut s = zero;
            s.acd_state = state;
            let len = write_lan_health_json(&s, &mut buf).unwrap();
            let text = core::str::from_utf8(&buf[..len]).unwrap();
            assert!(text.contains(needle));
        }

        // 5. Worst-case maximum-width snapshot fits cleanly inside LAN_HEALTH_JSON_MAX_LEN.
        let max_snap = LanHealthSnapshot {
            captured_ms: u64::MAX,
            verdict: LanHealthVerdict::Degraded,
            active_subsystems: u16::MAX,
            link_up: false,
            shutting_down: false,
            active_ip: Some(Ipv4Addr::new(255, 255, 255, 255)),
            auto_ip_mode: AutoIpMode::LinkLocalProbing,
            arp_neighbors: u16::MAX,
            mdns_peers: u16::MAX,
            lldp_neighbors: u16::MAX,
            igmp_groups: u16::MAX,
            acd_state: Some(AcdState::Announcing {
                announcements_sent: 2,
            }),
            acd_conflicts: u32::MAX,
            acd_retreats: u32::MAX,
            acl_denied: u32::MAX,
            malformed_frames: u32::MAX,
            arp_replies_sent: u32::MAX,
            icmp_echo_replies_sent: u32::MAX,
            sntp_replies_sent: u32::MAX,
            beacon_tx_frames: u32::MAX,
            beacon_rx_accepted: u32::MAX,
            wol_wakes_matched: u32::MAX,
            ptp_locked: false,
            ptp_offset_ns: Some(i64::MIN),
            ptp_mean_path_delay_ns: Some(i64::MIN),
            ptp_smoothed_offset_ns: Some(i64::MIN),
            ptp_clock_updates: u32::MAX,
        };
        let max_len = write_lan_health_json(&max_snap, &mut buf).unwrap();
        assert!(max_len <= LAN_HEALTH_JSON_MAX_LEN);
        assert_eq!(max_len, 800);
        let max_json = core::str::from_utf8(&buf[..max_len]).unwrap();
        assert!(max_json.contains("\"captured_ms\":18446744073709551615"));
        assert!(max_json.contains("\"active_ip\":\"255.255.255.255\""));
        assert!(max_json.contains("\"ptp_offset_ns\":-9223372036854775808"));
        assert!(max_json.contains("\"ptp_mean_path_delay_ns\":-9223372036854775808"));
        assert!(max_json.contains("\"ptp_smoothed_offset_ns\":-9223372036854775808"));
        assert!(max_json.contains("\"ptp_clock_updates\":4294967295"));
        assert!(!max_json.contains("\"min\""));
        assert!(!max_json.contains("\"min_"));
    }
}
