//! Zero-allocation `#![no_std]` unified LAN service stack health summary.
//!
//! [`LanHealthSnapshot`] aggregates carrier state, IPv4 provisioning mode, active subsystem
//! presence, neighbor and peer gauges, conflict/ACL/malformed counters, protocol reply counts,
//! and IEEE 1588v2 PTPv2 clock lock telemetry from [`crate::LanServiceStack`] into a single
//! `Copy` summary struct with a deterministic [`LanHealthVerdict`]. Uses no heap allocation,
//! floating-point math, 64-bit division, variable 64-bit shifts, or `unsafe` code.

use crate::Ipv4Addr;
use crate::acd::AcdState;
use crate::auto_ip::AutoIpMode;
use lemnos_contract_mcu_registry::DeviceHealth;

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
    /// Saturating sum of malformed frame counters across ACL, PTP, IGMP, LLDP RX, beacon RX, WoL,
    /// and the link responder.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MacAddr;
    use crate::dhcpv4_client::Dhcpv4Lease;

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
        ];
        let mut combined = 0u16;
        for (idx, bit) in bits.into_iter().enumerate() {
            assert_eq!(bit, 1u16 << idx);
            assert_eq!(combined & bit, 0);
            combined |= bit;
        }
        assert_eq!(combined.count_ones(), 14);
    }
}
