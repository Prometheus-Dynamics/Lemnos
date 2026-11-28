//! Zero-allocation `#![no_std]` RFC 5227 IPv4 Address Conflict Detection (ACD).
//!
//! Builds 42-byte broadcast Ethernet II + ARP Probe and ARP Announcement frames, drives the
//! RFC 5227 probing and announcing schedule, and handles active address conflicts using
//! configurable defense policies without heap allocation, floating-point math, 64-bit division,
//! or `unsafe` code.

use crate::arp_cache::ARP_FRAME_LEN;
use crate::frame::{EthernetHeader, build_eth_arp_frame};
use crate::link_local::{ArpPacket, ETHERTYPE_ARP};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Number of ARP Probes transmitted before claiming a candidate address (RFC 5227 §9 `PROBE_NUM`).
pub const ACD_PROBE_NUM: u8 = 3;

/// Initial wait before probing in milliseconds (RFC 5227 §9 `PROBE_WAIT`).
pub const ACD_PROBE_WAIT_MS: u32 = 1_000;

/// Deterministic spacing between consecutive ARP Probes in milliseconds, within RFC 5227 §9
/// `[PROBE_MIN = 1 s, PROBE_MAX = 2 s]`.
pub const ACD_PROBE_INTERVAL_MS: u32 = 1_000;

/// Wait after the final ARP Probe before the first ARP Announcement in milliseconds
/// (RFC 5227 §9 `ANNOUNCE_WAIT`).
pub const ACD_ANNOUNCE_WAIT_MS: u32 = 2_000;

/// Number of ARP Announcements transmitted when claiming an address (RFC 5227 §9 `ANNOUNCE_NUM`).
pub const ACD_ANNOUNCE_NUM: u8 = 2;

/// Interval between consecutive ARP Announcements in milliseconds
/// (RFC 5227 §9 `ANNOUNCE_INTERVAL`).
pub const ACD_ANNOUNCE_INTERVAL_MS: u32 = 2_000;

/// Minimum interval between conflict defense announcements in milliseconds
/// (RFC 5227 §2.4 `DEFEND_INTERVAL`).
pub const ACD_DEFEND_INTERVAL_MS: u32 = 10_000;

/// Wire length in bytes of a complete Ethernet II + RFC 5227 ARP frame (`42`).
pub const ACD_FRAME_LEN: usize = ARP_FRAME_LEN;

/// Half-range threshold for wrap-safe 32-bit modular time comparisons (`2^31`).
const WRAP_HALF_MS: u32 = 0x8000_0000;

const fn clamp_nonzero_ms(ms: u32) -> u32 {
    if ms == 0 { 1 } else { ms }
}

const fn is_time_due(now_ms: u32, due_ms: u32) -> bool {
    now_ms.wrapping_sub(due_ms) < WRAP_HALF_MS
}

/// Encodes a 42-byte RFC 5227 §2.1.1 broadcast Ethernet II + ARP Probe frame for `target_ip`.
///
/// Sets Ethernet destination to broadcast, Ethernet source and ARP sender MAC to `src_mac`, ARP
/// opcode to Request, ARP sender IP to `0.0.0.0`, ARP target MAC to `00:00:00:00:00:00`, and ARP
/// target IP to `target_ip`.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` when `target_ip` is `0.0.0.0`, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < ACD_FRAME_LEN`.
pub fn build_acd_probe_frame(
    src_mac: MacAddr,
    target_ip: Ipv4Addr,
    out: &mut [u8],
) -> Result<usize> {
    if target_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let pkt = ArpPacket::probe(src_mac, target_ip);
    build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &pkt, out)
}

/// Encodes a 42-byte RFC 5227 §2.3 broadcast Ethernet II + ARP Announcement frame for `local_ip`.
///
/// Sets Ethernet destination to broadcast, Ethernet source and ARP sender MAC to `src_mac`, ARP
/// opcode to Request, both ARP sender IP and target IP to `local_ip`, and ARP target MAC to
/// `00:00:00:00:00:00`.
///
/// Returns `Err(Status::INVALID_ARGUMENT)` when `local_ip` is `0.0.0.0`, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out.len() < ACD_FRAME_LEN`.
pub fn build_acd_announcement_frame(
    src_mac: MacAddr,
    local_ip: Ipv4Addr,
    out: &mut [u8],
) -> Result<usize> {
    if local_ip.is_unspecified() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let pkt = ArpPacket::announce(src_mac, local_ip);
    build_eth_arp_frame(src_mac, MacAddr::BROADCAST, &pkt, out)
}

/// Lifecycle phase of an RFC 5227 [`AcdMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AcdState {
    /// Monitor is inactive and ignores incoming ARP traffic.
    Idle,
    /// Transmitting RFC 5227 §2.1.1 ARP Probes before using the candidate address.
    Probing {
        /// Number of ARP Probes already transmitted.
        probes_sent: u8,
    },
    /// Transmitting RFC 5227 §2.3 ARP Announcements to claim the address.
    Announcing {
        /// Number of ARP Announcements already transmitted.
        announcements_sent: u8,
    },
    /// Address is in active use and monitored for RFC 5227 §2.4 conflicts.
    Active,
    /// Conflict forced immediate retreat from the candidate address.
    Conflicted {
        /// Ethernet MAC address of the conflicting peer.
        peer_mac: MacAddr,
    },
}

/// RFC 5227 §2.4 conflict response policy while announcing or actively using an IPv4 address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AcdDefensePolicy {
    /// RFC 5227 §2.4(b): send one ARP Announcement defense for the first conflict; if a second
    /// conflict arrives within `defend_interval_ms`, retreat to [`AcdState::Conflicted`]. If at
    /// least `defend_interval_ms` has elapsed since the previous defense, defend again.
    #[default]
    DefendOnce,
    /// Defend active conflicts with ARP Announcements rate-limited to at most once per
    /// `defend_interval_ms`, suppressing repeat frames inside the interval while staying active.
    DefendAlways,
    /// RFC 5227 §2.4(a): retreat immediately to [`AcdState::Conflicted`] on any active conflict
    /// without sending a defense announcement.
    RetreatImmediately,
}

/// Outcome of inspecting an incoming ARP packet or Ethernet II frame in [`AcdMonitor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AcdRxEvent {
    /// Frame was non-ARP, malformed, echoed from our own MAC, non-conflicting, or received while
    /// idle or already conflicted.
    Ignored,
    /// Wrote a 42-byte RFC 5227 ARP Announcement defense frame into `out[..len]`.
    Defend(usize),
    /// Conflict detected under [`AcdDefensePolicy::DefendAlways`] inside `defend_interval_ms`;
    /// repeat announcement suppressed while remaining active.
    DefenseSuppressed,
    /// Host must immediately stop using `conflict_ip`.
    Retreat {
        /// Local IPv4 address claimed by another host on the link.
        conflict_ip: Ipv4Addr,
        /// Ethernet MAC address of the conflicting peer.
        peer_mac: MacAddr,
    },
}

/// Saturating RFC 5227 Address Conflict Detection counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AcdStats {
    /// Total ARP Probes transmitted.
    pub probes_sent: u32,
    /// Total ARP Announcements transmitted, including defense announcements.
    pub announcements_sent: u32,
    /// Total address conflicts detected across probing, announcing, and active states.
    pub conflicts_detected: u32,
    /// Total conflict defense announcements transmitted.
    pub defenses_sent: u32,
    /// Total conflict retreats into [`AcdState::Conflicted`].
    pub retreats: u32,
}

impl AcdStats {
    /// Returns a zeroed counter snapshot usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            probes_sent: 0,
            announcements_sent: 0,
            conflicts_detected: 0,
            defenses_sent: 0,
            retreats: 0,
        }
    }
}

/// Zero-allocation `#![no_std]` RFC 5227 IPv4 Address Conflict Detection monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcdMonitor {
    local_mac: MacAddr,
    candidate_ip: Option<Ipv4Addr>,
    state: AcdState,
    policy: AcdDefensePolicy,
    probe_interval_ms: u32,
    announce_wait_ms: u32,
    announce_interval_ms: u32,
    defend_interval_ms: u32,
    next_due_ms: Option<u32>,
    last_defend_ms: Option<u32>,
    stats: AcdStats,
}

impl AcdMonitor {
    /// Creates an idle monitor for `local_mac` using RFC 5227 default timings and
    /// [`AcdDefensePolicy::DefendOnce`].
    pub const fn new(local_mac: MacAddr) -> Self {
        Self {
            local_mac,
            candidate_ip: None,
            state: AcdState::Idle,
            policy: AcdDefensePolicy::DefendOnce,
            probe_interval_ms: ACD_PROBE_INTERVAL_MS,
            announce_wait_ms: ACD_ANNOUNCE_WAIT_MS,
            announce_interval_ms: ACD_ANNOUNCE_INTERVAL_MS,
            defend_interval_ms: ACD_DEFEND_INTERVAL_MS,
            next_due_ms: None,
            last_defend_ms: None,
            stats: AcdStats::zero(),
        }
    }

    /// Sets the active conflict defense policy.
    pub const fn with_policy(mut self, policy: AcdDefensePolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Sets the defense rate-limit interval in milliseconds (`0` is clamped to `1` ms).
    pub const fn with_defend_interval_ms(mut self, interval_ms: u32) -> Self {
        self.defend_interval_ms = clamp_nonzero_ms(interval_ms);
        self
    }

    /// Sets the spacing between consecutive ARP Probes in milliseconds (`0` is clamped to `1` ms).
    pub const fn with_probe_interval_ms(mut self, interval_ms: u32) -> Self {
        self.probe_interval_ms = clamp_nonzero_ms(interval_ms);
        self
    }

    /// Sets the wait after the final ARP Probe before announcing in milliseconds (`0` is clamped
    /// to `1` ms).
    pub const fn with_announce_wait_ms(mut self, wait_ms: u32) -> Self {
        self.announce_wait_ms = clamp_nonzero_ms(wait_ms);
        self
    }

    /// Sets the spacing between consecutive ARP Announcements in milliseconds (`0` is clamped to
    /// `1` ms).
    pub const fn with_announce_interval_ms(mut self, interval_ms: u32) -> Self {
        self.announce_interval_ms = clamp_nonzero_ms(interval_ms);
        self
    }

    /// Begins RFC 5227 probing for `candidate_ip` starting at `now_ms`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `candidate_ip` is `0.0.0.0`.
    pub fn start_probing(&mut self, candidate_ip: Ipv4Addr, now_ms: u32) -> Result<()> {
        if candidate_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.candidate_ip = Some(candidate_ip);
        self.state = AcdState::Probing { probes_sent: 0 };
        self.next_due_ms = Some(now_ms);
        self.last_defend_ms = None;
        Ok(())
    }

    /// Arms immediate active conflict monitoring for `local_ip` without probing or announcing.
    ///
    /// Calling this repeatedly with the same `local_ip` while already [`AcdState::Active`] is
    /// idempotent and preserves the previous defense timestamp. Returns
    /// `Err(Status::INVALID_ARGUMENT)` when `local_ip` is `0.0.0.0`.
    pub fn start_active(&mut self, local_ip: Ipv4Addr, now_ms: u32) -> Result<()> {
        let _ = now_ms;
        if local_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.candidate_ip == Some(local_ip) && self.state == AcdState::Active {
            self.next_due_ms = None;
            return Ok(());
        }
        self.candidate_ip = Some(local_ip);
        self.state = AcdState::Active;
        self.next_due_ms = None;
        self.last_defend_ms = None;
        Ok(())
    }

    /// Begins RFC 5227 gratuitous ARP announcing for `local_ip` starting at `now_ms`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `local_ip` is `0.0.0.0`.
    pub fn start_announcing(&mut self, local_ip: Ipv4Addr, now_ms: u32) -> Result<()> {
        if local_ip.is_unspecified() {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.candidate_ip = Some(local_ip);
        self.state = AcdState::Announcing {
            announcements_sent: 0,
        };
        self.next_due_ms = Some(now_ms);
        self.last_defend_ms = None;
        Ok(())
    }

    /// Returns the monitor to [`AcdState::Idle`], clearing the candidate address and timers while
    /// preserving cumulative statistics.
    pub fn reset(&mut self) {
        self.candidate_ip = None;
        self.state = AcdState::Idle;
        self.next_due_ms = None;
        self.last_defend_ms = None;
    }

    /// Advances the probing or announcing schedule at wrap-safe monotonic timestamp `now_ms` and
    /// writes any due 42-byte Ethernet II + ARP frame into `out`.
    ///
    /// Returns `Ok(Some(len))` when a frame was written, `Ok(None)` when idle or not yet due, or
    /// `Err(Status::BUFFER_TOO_SMALL)` without advancing state when `out.len() < ACD_FRAME_LEN`.
    pub fn poll_tx(&mut self, now_ms: u32, out: &mut [u8]) -> Result<Option<usize>> {
        let (Some(ip), Some(due_ms)) = (self.candidate_ip, self.next_due_ms) else {
            return Ok(None);
        };
        if !is_time_due(now_ms, due_ms) {
            return Ok(None);
        }

        match self.state {
            AcdState::Probing { probes_sent } => {
                if probes_sent < ACD_PROBE_NUM {
                    let len = build_acd_probe_frame(self.local_mac, ip, out)?;
                    let next_probes = probes_sent.saturating_add(1);
                    self.state = AcdState::Probing {
                        probes_sent: next_probes,
                    };
                    self.stats.probes_sent = self.stats.probes_sent.saturating_add(1);
                    self.next_due_ms = if next_probes < ACD_PROBE_NUM {
                        Some(now_ms.wrapping_add(self.probe_interval_ms))
                    } else {
                        Some(now_ms.wrapping_add(self.announce_wait_ms))
                    };
                    Ok(Some(len))
                } else {
                    let len = build_acd_announcement_frame(self.local_mac, ip, out)?;
                    self.stats.announcements_sent = self.stats.announcements_sent.saturating_add(1);
                    self.state = AcdState::Announcing {
                        announcements_sent: 1,
                    };
                    self.next_due_ms = Some(now_ms.wrapping_add(self.announce_interval_ms));
                    Ok(Some(len))
                }
            }
            AcdState::Announcing { announcements_sent } => {
                let len = build_acd_announcement_frame(self.local_mac, ip, out)?;
                let next_announcements = announcements_sent.saturating_add(1);
                self.stats.announcements_sent = self.stats.announcements_sent.saturating_add(1);
                if next_announcements >= ACD_ANNOUNCE_NUM {
                    self.state = AcdState::Active;
                    self.next_due_ms = None;
                } else {
                    self.state = AcdState::Announcing {
                        announcements_sent: next_announcements,
                    };
                    self.next_due_ms = Some(now_ms.wrapping_add(self.announce_interval_ms));
                }
                Ok(Some(len))
            }
            AcdState::Idle | AcdState::Active | AcdState::Conflicted { .. } => Ok(None),
        }
    }

    /// Returns the wrap-safe 32-bit monotonic timestamp when [`Self::poll_tx`] next expects to emit
    /// a frame, or `None` when no transmit is scheduled.
    pub const fn next_action_ms(&self) -> Option<u32> {
        self.next_due_ms
    }

    /// Inspects a parsed RFC 826 [`ArpPacket`] for RFC 5227 address conflicts at `now_ms`.
    ///
    /// Writes a 42-byte ARP Announcement defense frame into `out` when returning
    /// [`AcdRxEvent::Defend`]. Returns `Err(Status::BUFFER_TOO_SMALL)` without mutating state or
    /// statistics when a defense announcement is required and `out.len() < ACD_FRAME_LEN`.
    pub fn handle_arp_packet(
        &mut self,
        arp: &ArpPacket,
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<AcdRxEvent> {
        let Some(ip) = self.candidate_ip else {
            return Ok(AcdRxEvent::Ignored);
        };
        if arp.sender_mac == self.local_mac {
            return Ok(AcdRxEvent::Ignored);
        }

        match self.state {
            AcdState::Idle | AcdState::Conflicted { .. } => Ok(AcdRxEvent::Ignored),
            AcdState::Probing { .. } => {
                let peer_claims_ip = arp.sender_ip == ip;
                let simultaneous_probe = arp.sender_ip.is_unspecified() && arp.target_ip == ip;
                if !peer_claims_ip && !simultaneous_probe {
                    return Ok(AcdRxEvent::Ignored);
                }
                self.stats.conflicts_detected = self.stats.conflicts_detected.saturating_add(1);
                self.stats.retreats = self.stats.retreats.saturating_add(1);
                self.state = AcdState::Conflicted {
                    peer_mac: arp.sender_mac,
                };
                self.next_due_ms = None;
                Ok(AcdRxEvent::Retreat {
                    conflict_ip: ip,
                    peer_mac: arp.sender_mac,
                })
            }
            AcdState::Announcing { .. } | AcdState::Active => {
                if arp.sender_ip != ip {
                    return Ok(AcdRxEvent::Ignored);
                }
                let within_interval = match self.last_defend_ms {
                    Some(prev) => now_ms.wrapping_sub(prev) < self.defend_interval_ms,
                    None => false,
                };
                match self.policy {
                    AcdDefensePolicy::RetreatImmediately => {
                        self.stats.conflicts_detected =
                            self.stats.conflicts_detected.saturating_add(1);
                        self.stats.retreats = self.stats.retreats.saturating_add(1);
                        self.state = AcdState::Conflicted {
                            peer_mac: arp.sender_mac,
                        };
                        self.next_due_ms = None;
                        Ok(AcdRxEvent::Retreat {
                            conflict_ip: ip,
                            peer_mac: arp.sender_mac,
                        })
                    }
                    AcdDefensePolicy::DefendOnce => {
                        if within_interval {
                            self.stats.conflicts_detected =
                                self.stats.conflicts_detected.saturating_add(1);
                            self.stats.retreats = self.stats.retreats.saturating_add(1);
                            self.state = AcdState::Conflicted {
                                peer_mac: arp.sender_mac,
                            };
                            self.next_due_ms = None;
                            Ok(AcdRxEvent::Retreat {
                                conflict_ip: ip,
                                peer_mac: arp.sender_mac,
                            })
                        } else {
                            let len = build_acd_announcement_frame(self.local_mac, ip, out)?;
                            self.last_defend_ms = Some(now_ms);
                            self.stats.conflicts_detected =
                                self.stats.conflicts_detected.saturating_add(1);
                            self.stats.defenses_sent = self.stats.defenses_sent.saturating_add(1);
                            self.stats.announcements_sent =
                                self.stats.announcements_sent.saturating_add(1);
                            Ok(AcdRxEvent::Defend(len))
                        }
                    }
                    AcdDefensePolicy::DefendAlways => {
                        if within_interval {
                            self.stats.conflicts_detected =
                                self.stats.conflicts_detected.saturating_add(1);
                            Ok(AcdRxEvent::DefenseSuppressed)
                        } else {
                            let len = build_acd_announcement_frame(self.local_mac, ip, out)?;
                            self.last_defend_ms = Some(now_ms);
                            self.stats.conflicts_detected =
                                self.stats.conflicts_detected.saturating_add(1);
                            self.stats.defenses_sent = self.stats.defenses_sent.saturating_add(1);
                            self.stats.announcements_sent =
                                self.stats.announcements_sent.saturating_add(1);
                            Ok(AcdRxEvent::Defend(len))
                        }
                    }
                }
            }
        }
    }

    /// Inspects an untrusted incoming Ethernet II frame for RFC 5227 ARP conflicts at `now_ms`.
    ///
    /// Non-ARP and malformed frames return `Ok(AcdRxEvent::Ignored)`.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<AcdRxEvent> {
        let Ok((eth, payload)) = EthernetHeader::parse(frame) else {
            return Ok(AcdRxEvent::Ignored);
        };
        if eth.ethertype != ETHERTYPE_ARP {
            return Ok(AcdRxEvent::Ignored);
        }
        let Ok(arp) = ArpPacket::parse(payload) else {
            return Ok(AcdRxEvent::Ignored);
        };
        self.handle_arp_packet(&arp, now_ms, out)
    }

    /// Returns the local hardware Ethernet MAC address.
    pub const fn local_mac(&self) -> MacAddr {
        self.local_mac
    }

    /// Returns the currently monitored IPv4 address, or `None` while idle.
    pub const fn candidate_ip(&self) -> Option<Ipv4Addr> {
        self.candidate_ip
    }

    /// Returns the current [`AcdState`].
    pub const fn state(&self) -> AcdState {
        self.state
    }

    /// Returns the configured [`AcdDefensePolicy`].
    pub const fn policy(&self) -> AcdDefensePolicy {
        self.policy
    }

    /// Returns the configured defense interval in milliseconds.
    pub const fn defend_interval_ms(&self) -> u32 {
        self.defend_interval_ms
    }

    /// Returns a snapshot of cumulative RFC 5227 statistics.
    pub const fn stats(&self) -> AcdStats {
        self.stats
    }

    /// Resets cumulative statistics to zero without altering the current state.
    pub fn reset_stats(&mut self) {
        self.stats = AcdStats::zero();
    }

    /// Returns `true` when the monitor is in [`AcdState::Active`].
    pub const fn is_active(&self) -> bool {
        matches!(self.state, AcdState::Active)
    }

    /// Returns `true` when the monitor is in [`AcdState::Conflicted`].
    pub const fn is_conflicted(&self) -> bool {
        matches!(self.state, AcdState::Conflicted { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::ETHERTYPE_IPV4;
    use crate::link_local::ArpOpcode;

    const LOCAL_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const PEER_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const PEER2_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const LOCAL_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 42);
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 77);

    fn parse_arp_frame(frame: &[u8]) -> (EthernetHeader, ArpPacket) {
        let (eth, payload) = EthernetHeader::parse(frame).unwrap();
        assert_eq!(eth.ethertype, ETHERTYPE_ARP);
        let arp = ArpPacket::parse(payload).unwrap();
        (eth, arp)
    }

    #[test]
    fn const_construction_constants_and_wire_builders() {
        let probe_num = ACD_PROBE_NUM;
        let probe_wait = ACD_PROBE_WAIT_MS;
        let probe_interval = ACD_PROBE_INTERVAL_MS;
        let announce_wait = ACD_ANNOUNCE_WAIT_MS;
        let announce_num = ACD_ANNOUNCE_NUM;
        let announce_interval = ACD_ANNOUNCE_INTERVAL_MS;
        let defend_interval = ACD_DEFEND_INTERVAL_MS;
        let frame_len = ACD_FRAME_LEN;

        assert_eq!(probe_num, 3);
        assert_eq!(probe_wait, 1_000);
        assert_eq!(probe_interval, 1_000);
        assert_eq!(announce_wait, 2_000);
        assert_eq!(announce_num, 2);
        assert_eq!(announce_interval, 2_000);
        assert_eq!(defend_interval, 10_000);
        assert_eq!(frame_len, 42);

        const MON: AcdMonitor = AcdMonitor::new(LOCAL_MAC)
            .with_policy(AcdDefensePolicy::DefendAlways)
            .with_defend_interval_ms(0)
            .with_probe_interval_ms(0)
            .with_announce_wait_ms(0)
            .with_announce_interval_ms(0);
        const MON_MAC: MacAddr = MON.local_mac();
        const MON_STATE: AcdState = MON.state();
        const MON_POLICY: AcdDefensePolicy = MON.policy();
        const MON_DEFEND_MS: u32 = MON.defend_interval_ms();
        const MON_STATS: AcdStats = MON.stats();
        const MON_ACTIVE: bool = MON.is_active();
        const MON_CONFLICTED: bool = MON.is_conflicted();

        let mon_mac = MON_MAC;
        let mon_state = MON_STATE;
        let mon_policy = MON_POLICY;
        let mon_defend_ms = MON_DEFEND_MS;
        let mon_stats = MON_STATS;
        let mon_active = MON_ACTIVE;
        let mon_conflicted = MON_CONFLICTED;

        assert_eq!(mon_mac, LOCAL_MAC);
        assert_eq!(mon_state, AcdState::Idle);
        assert_eq!(mon_policy, AcdDefensePolicy::DefendAlways);
        assert_eq!(mon_defend_ms, 1);
        assert_eq!(mon_stats, AcdStats::zero());
        assert!(!mon_active);
        assert!(!mon_conflicted);
        assert_eq!(MON.candidate_ip(), None);
        assert_eq!(MON.next_action_ms(), None);

        let mut buf = [0u8; ACD_FRAME_LEN];
        let mut short = [0u8; ACD_FRAME_LEN - 1];

        assert_eq!(
            build_acd_probe_frame(LOCAL_MAC, Ipv4Addr::UNSPECIFIED, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_acd_probe_frame(LOCAL_MAC, LOCAL_IP, &mut short),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let probe_len = build_acd_probe_frame(LOCAL_MAC, LOCAL_IP, &mut buf).unwrap();
        assert_eq!(probe_len, ACD_FRAME_LEN);
        let (eth, arp) = parse_arp_frame(&buf[..probe_len]);
        assert_eq!(eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(eth.src_mac, LOCAL_MAC);
        assert_eq!(arp.opcode, ArpOpcode::Request);
        assert_eq!(arp.sender_mac, LOCAL_MAC);
        assert_eq!(arp.sender_ip, Ipv4Addr::UNSPECIFIED);
        assert_eq!(arp.target_mac, MacAddr::ZERO);
        assert_eq!(arp.target_ip, LOCAL_IP);
        assert!(arp.is_probe());

        assert_eq!(
            build_acd_announcement_frame(LOCAL_MAC, Ipv4Addr::UNSPECIFIED, &mut buf),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_acd_announcement_frame(LOCAL_MAC, LOCAL_IP, &mut short),
            Err(Status::BUFFER_TOO_SMALL)
        );
        let ann_len = build_acd_announcement_frame(LOCAL_MAC, LOCAL_IP, &mut buf).unwrap();
        assert_eq!(ann_len, ACD_FRAME_LEN);
        let (eth, arp) = parse_arp_frame(&buf[..ann_len]);
        assert_eq!(eth.dst_mac, MacAddr::BROADCAST);
        assert_eq!(eth.src_mac, LOCAL_MAC);
        assert_eq!(arp.opcode, ArpOpcode::Request);
        assert_eq!(arp.sender_mac, LOCAL_MAC);
        assert_eq!(arp.sender_ip, LOCAL_IP);
        assert_eq!(arp.target_mac, MacAddr::ZERO);
        assert_eq!(arp.target_ip, LOCAL_IP);
        assert!(arp.is_announcement());
    }

    #[test]
    fn probing_to_announcing_to_active_cadence_and_wraparound() {
        let mut mon = AcdMonitor::new(LOCAL_MAC);
        let mut out = [0u8; ACD_FRAME_LEN];
        let mut tiny = [0u8; ACD_FRAME_LEN - 1];

        assert_eq!(
            mon.start_probing(Ipv4Addr::UNSPECIFIED, 1_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            mon.start_announcing(Ipv4Addr::UNSPECIFIED, 1_000),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            mon.start_active(Ipv4Addr::UNSPECIFIED, 1_000),
            Err(Status::INVALID_ARGUMENT)
        );

        // Start near u32::MAX to verify 32-bit timer wraparound.
        let t0 = u32::MAX - 1_500;
        mon.start_probing(LOCAL_IP, t0).unwrap();
        assert_eq!(mon.state(), AcdState::Probing { probes_sent: 0 });
        assert_eq!(mon.next_action_ms(), Some(t0));

        // Before due time -> idle.
        assert_eq!(mon.poll_tx(t0.wrapping_sub(1), &mut out), Ok(None));

        // Buffer too small preserves state and counters.
        assert_eq!(mon.poll_tx(t0, &mut tiny), Err(Status::BUFFER_TOO_SMALL));
        assert_eq!(mon.state(), AcdState::Probing { probes_sent: 0 });
        assert_eq!(mon.stats().probes_sent, 0);

        // Probe #1 at t0.
        assert_eq!(mon.poll_tx(t0, &mut out), Ok(Some(ACD_FRAME_LEN)));
        let (_, p1) = parse_arp_frame(&out);
        assert!(p1.is_probe());
        assert_eq!(p1.target_ip, LOCAL_IP);
        assert_eq!(mon.state(), AcdState::Probing { probes_sent: 1 });
        let t1 = t0.wrapping_add(ACD_PROBE_INTERVAL_MS);
        assert_eq!(mon.next_action_ms(), Some(t1));

        // Probe #2 at t1.
        assert_eq!(mon.poll_tx(t1.wrapping_sub(1), &mut out), Ok(None));
        assert_eq!(mon.poll_tx(t1, &mut out), Ok(Some(ACD_FRAME_LEN)));
        assert_eq!(mon.state(), AcdState::Probing { probes_sent: 2 });
        let t2 = t1.wrapping_add(ACD_PROBE_INTERVAL_MS);
        assert_eq!(mon.next_action_ms(), Some(t2));

        // Probe #3 at t2 (wrapped past 0).
        assert_eq!(mon.poll_tx(t2, &mut out), Ok(Some(ACD_FRAME_LEN)));
        assert_eq!(mon.state(), AcdState::Probing { probes_sent: 3 });
        let t_ann1 = t2.wrapping_add(ACD_ANNOUNCE_WAIT_MS);
        assert_eq!(mon.next_action_ms(), Some(t_ann1));

        // Announcement #1 after ANNOUNCE_WAIT_MS.
        assert_eq!(mon.poll_tx(t_ann1.wrapping_sub(1), &mut out), Ok(None));
        assert_eq!(mon.poll_tx(t_ann1, &mut out), Ok(Some(ACD_FRAME_LEN)));
        let (_, a1) = parse_arp_frame(&out);
        assert!(a1.is_announcement());
        assert_eq!(a1.sender_ip, LOCAL_IP);
        assert_eq!(
            mon.state(),
            AcdState::Announcing {
                announcements_sent: 1
            }
        );
        let t_ann2 = t_ann1.wrapping_add(ACD_ANNOUNCE_INTERVAL_MS);
        assert_eq!(mon.next_action_ms(), Some(t_ann2));

        // Announcement #2 transitions directly to Active.
        assert_eq!(mon.poll_tx(t_ann2, &mut out), Ok(Some(ACD_FRAME_LEN)));
        let (_, a2) = parse_arp_frame(&out);
        assert!(a2.is_announcement());
        assert_eq!(mon.state(), AcdState::Active);
        assert!(mon.is_active());
        assert_eq!(mon.next_action_ms(), None);
        assert_eq!(mon.poll_tx(t_ann2.wrapping_add(5_000), &mut out), Ok(None));

        assert_eq!(
            mon.stats(),
            AcdStats {
                probes_sent: 3,
                announcements_sent: 2,
                conflicts_detected: 0,
                defenses_sent: 0,
                retreats: 0,
            }
        );

        // Standalone start_announcing emits 2 announcements and becomes Active.
        mon.start_announcing(LOCAL_IP, 10_000).unwrap();
        assert_eq!(mon.poll_tx(10_000, &mut out), Ok(Some(ACD_FRAME_LEN)));
        assert_eq!(
            mon.state(),
            AcdState::Announcing {
                announcements_sent: 1
            }
        );
        assert_eq!(mon.poll_tx(12_000, &mut out), Ok(Some(ACD_FRAME_LEN)));
        assert_eq!(mon.state(), AcdState::Active);
        assert_eq!(mon.stats().announcements_sent, 4);
    }

    #[test]
    fn probing_conflicts_from_active_peer_and_simultaneous_probe() {
        let mut mon = AcdMonitor::new(LOCAL_MAC);
        let mut out = [0u8; ACD_FRAME_LEN];
        let mut rx = [0u8; ACD_FRAME_LEN];

        mon.start_probing(LOCAL_IP, 1_000).unwrap();
        assert_eq!(mon.poll_tx(1_000, &mut out), Ok(Some(ACD_FRAME_LEN)));

        // Own-MAC echo and unrelated peer ARP are ignored.
        let echo = ArpPacket::probe(LOCAL_MAC, LOCAL_IP);
        assert_eq!(
            mon.handle_arp_packet(&echo, 1_050, &mut out),
            Ok(AcdRxEvent::Ignored)
        );
        let other = ArpPacket::announce(PEER_MAC, PEER_IP);
        assert_eq!(
            mon.handle_arp_packet(&other, 1_060, &mut out),
            Ok(AcdRxEvent::Ignored)
        );

        // Simultaneous peer ARP Probe for the same candidate IP forces immediate retreat.
        let peer_probe_len = build_acd_probe_frame(PEER_MAC, LOCAL_IP, &mut rx).unwrap();
        assert_eq!(
            mon.handle_ethernet_frame(&rx[..peer_probe_len], 1_100, &mut out),
            Ok(AcdRxEvent::Retreat {
                conflict_ip: LOCAL_IP,
                peer_mac: PEER_MAC,
            })
        );
        assert_eq!(mon.state(), AcdState::Conflicted { peer_mac: PEER_MAC });
        assert!(mon.is_conflicted());
        assert_eq!(mon.next_action_ms(), None);
        assert_eq!(mon.poll_tx(2_000, &mut out), Ok(None));

        // Further ARP traffic while Conflicted is ignored.
        assert_eq!(
            mon.handle_ethernet_frame(&rx[..peer_probe_len], 1_200, &mut out),
            Ok(AcdRxEvent::Ignored)
        );

        // Restart probing and hit an active peer claiming LOCAL_IP as sender_ip.
        mon.start_probing(LOCAL_IP, 5_000).unwrap();
        let peer_claim = ArpPacket::reply(PEER2_MAC, LOCAL_IP, LOCAL_MAC, Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            mon.handle_arp_packet(&peer_claim, 5_100, &mut out),
            Ok(AcdRxEvent::Retreat {
                conflict_ip: LOCAL_IP,
                peer_mac: PEER2_MAC,
            })
        );
        assert_eq!(
            mon.state(),
            AcdState::Conflicted {
                peer_mac: PEER2_MAC
            }
        );
        assert_eq!(mon.stats().conflicts_detected, 2);
        assert_eq!(mon.stats().retreats, 2);
        assert_eq!(mon.stats().defenses_sent, 0);
    }

    #[test]
    fn active_conflict_defense_policies_and_frame_filtering() {
        let mut out = [0u8; ACD_FRAME_LEN];
        let mut tiny = [0u8; ACD_FRAME_LEN - 1];
        let conflict_arp = ArpPacket::announce(PEER_MAC, LOCAL_IP);
        let peer_req_for_us = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: PEER_MAC,
            sender_ip: PEER_IP,
            target_mac: MacAddr::ZERO,
            target_ip: LOCAL_IP,
        };
        let peer_probe = ArpPacket::probe(PEER_MAC, LOCAL_IP);

        // 1. DefendOnce: defends first conflict, retreats on second within DEFEND_INTERVAL,
        //    and defends again if >= DEFEND_INTERVAL elapsed (including wraparound).
        let mut mon = AcdMonitor::new(LOCAL_MAC);
        let t_base = u32::MAX - 5_000;
        mon.start_active(LOCAL_IP, t_base).unwrap();

        // Normal ARP request targeting our IP from a distinct peer IP is not a conflict.
        assert_eq!(
            mon.handle_arp_packet(&peer_req_for_us, t_base, &mut out),
            Ok(AcdRxEvent::Ignored)
        );
        // Peer ARP Probe (sender_ip == 0.0.0.0) while Active is not an active-use conflict.
        assert_eq!(
            mon.handle_arp_packet(&peer_probe, t_base, &mut out),
            Ok(AcdRxEvent::Ignored)
        );

        // Buffer too small during defense leaves state and stats unchanged.
        assert_eq!(
            mon.handle_arp_packet(&conflict_arp, t_base, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(mon.stats().conflicts_detected, 0);
        assert_eq!(mon.stats().defenses_sent, 0);

        // First conflict -> Defend(42).
        assert_eq!(
            mon.handle_arp_packet(&conflict_arp, t_base, &mut out),
            Ok(AcdRxEvent::Defend(ACD_FRAME_LEN))
        );
        let (_, def_arp) = parse_arp_frame(&out);
        assert!(def_arp.is_announcement());
        assert_eq!(def_arp.sender_mac, LOCAL_MAC);
        assert_eq!(def_arp.sender_ip, LOCAL_IP);

        // Idempotent start_active preserves last_defend_ms!
        mon.start_active(LOCAL_IP, t_base.wrapping_add(100))
            .unwrap();

        // Conflict after DEFEND_INTERVAL (wrapped past u32::MAX) -> defends again!
        let t_after = t_base.wrapping_add(ACD_DEFEND_INTERVAL_MS);
        assert_eq!(
            mon.handle_arp_packet(&conflict_arp, t_after, &mut out),
            Ok(AcdRxEvent::Defend(ACD_FRAME_LEN))
        );
        assert!(mon.is_active());

        // Second conflict inside DEFEND_INTERVAL -> retreats!
        let t_inside = t_after.wrapping_add(ACD_DEFEND_INTERVAL_MS - 1);
        assert_eq!(
            mon.handle_arp_packet(&conflict_arp, t_inside, &mut out),
            Ok(AcdRxEvent::Retreat {
                conflict_ip: LOCAL_IP,
                peer_mac: PEER_MAC,
            })
        );
        assert_eq!(mon.state(), AcdState::Conflicted { peer_mac: PEER_MAC });
        assert_eq!(
            mon.stats(),
            AcdStats {
                probes_sent: 0,
                announcements_sent: 2,
                conflicts_detected: 3,
                defenses_sent: 2,
                retreats: 1,
            }
        );

        // 2. DefendAlways: rate-limits repeat defenses within DEFEND_INTERVAL without retreating.
        let mut always = AcdMonitor::new(LOCAL_MAC)
            .with_policy(AcdDefensePolicy::DefendAlways)
            .with_defend_interval_ms(5_000);
        always.start_active(LOCAL_IP, 1_000).unwrap();
        assert_eq!(
            always.handle_arp_packet(&conflict_arp, 1_000, &mut out),
            Ok(AcdRxEvent::Defend(ACD_FRAME_LEN))
        );
        assert_eq!(
            always.handle_arp_packet(&conflict_arp, 5_999, &mut out),
            Ok(AcdRxEvent::DefenseSuppressed)
        );
        assert!(always.is_active());
        assert_eq!(
            always.handle_arp_packet(&conflict_arp, 6_000, &mut out),
            Ok(AcdRxEvent::Defend(ACD_FRAME_LEN))
        );
        assert_eq!(always.stats().conflicts_detected, 3);
        assert_eq!(always.stats().defenses_sent, 2);
        assert_eq!(always.stats().retreats, 0);

        // 3. RetreatImmediately: retreats on first active conflict without sending a defense.
        let mut retreat =
            AcdMonitor::new(LOCAL_MAC).with_policy(AcdDefensePolicy::RetreatImmediately);
        retreat.start_active(LOCAL_IP, 1_000).unwrap();
        assert_eq!(
            retreat.handle_arp_packet(&conflict_arp, 1_000, &mut out),
            Ok(AcdRxEvent::Retreat {
                conflict_ip: LOCAL_IP,
                peer_mac: PEER_MAC,
            })
        );
        assert_eq!(retreat.stats().defenses_sent, 0);
        assert_eq!(retreat.stats().retreats, 1);

        // 4. Frame filtering: truncated, non-ARP, and malformed ARP frames are ignored.
        let mut filt = AcdMonitor::new(LOCAL_MAC);
        filt.start_active(LOCAL_IP, 1_000).unwrap();
        assert_eq!(
            filt.handle_ethernet_frame(&[0u8; 8], 1_000, &mut out),
            Ok(AcdRxEvent::Ignored)
        );
        let mut ipv4_frame = [0u8; 64];
        ipv4_frame[12..14].copy_from_slice(&ETHERTYPE_IPV4.to_be_bytes());
        assert_eq!(
            filt.handle_ethernet_frame(&ipv4_frame, 1_000, &mut out),
            Ok(AcdRxEvent::Ignored)
        );
        let mut bad_arp = [0u8; 42];
        bad_arp[12..14].copy_from_slice(&ETHERTYPE_ARP.to_be_bytes());
        assert_eq!(
            filt.handle_ethernet_frame(&bad_arp, 1_000, &mut out),
            Ok(AcdRxEvent::Ignored)
        );

        // 5. reset() clears state/candidate while preserving stats; reset_stats() zeroes stats.
        mon.reset();
        assert_eq!(mon.state(), AcdState::Idle);
        assert_eq!(mon.candidate_ip(), None);
        assert_eq!(mon.next_action_ms(), None);
        assert_eq!(mon.stats().conflicts_detected, 3);
        mon.reset_stats();
        assert_eq!(mon.stats(), AcdStats::zero());
    }
}
