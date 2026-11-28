//! Zero-allocation `#![no_std]` LAN peer health table, fleet summary, and `/v1/net/peers` JSON
//! writer.
//!
//! [`LanHealthPeerTable`] tracks decoded 64-byte `"NLH1"` [`LanHealthBeacon`] payloads received
//! from LAN peers via [`UdpBroadcastBeaconRx`] in a fixed-capacity inline table. It ages entries
//! with a wrap-safe 32-bit monotonic millisecond clock, evicts the oldest entry deterministically
//! when full, aggregates [`LanHealthFleetSummary`], and renders `/v1/net/peers` via
//! [`write_lan_health_peers_json`] without `core::fmt`, heap allocation, floating-point math,
//! 64-bit division, variable 64-bit shifts, or `unsafe` code.

use crate::auto_ip::AutoIpMode;
use crate::health::{LanHealthBeacon, LanHealthVerdict, decode_lan_health_beacon};
use crate::udp_beacon::{ReceivedBeacon, UdpBroadcastBeaconRx};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Default maximum number of peer entries tracked inline by [`LanHealthPeerTable`].
pub const DEFAULT_LAN_HEALTH_MAX_PEERS: usize = 8;

/// Default peer staleness timeout in milliseconds (`5_000` ms).
pub const DEFAULT_LAN_HEALTH_PEER_STALE_MS: u32 = 5_000;

/// Default peer expiry timeout in milliseconds (`15_000` ms).
pub const DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS: u32 = 15_000;

/// Upper bound in bytes for the outer `/v1/net/peers` JSON envelope and `summary` object (`256`).
pub const LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN: usize = 256;

/// Upper bound in bytes for one serialized peer object (including array comma separator) inside
/// the `/v1/net/peers` `peers` array (`512`).
pub const LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN: usize = 512;

/// Divides `n` by non-zero `d` using only 32-bit division and constant shifts so 32-bit targets
/// emit no 64-bit division helpers (`__udivdi3`, `__umoddi3`, `__divdi3`).
#[inline(always)]
const fn div_rem_u64_by_u16(n: u64, d: u16) -> (u64, u16) {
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
    let r0 = n0 % d32;

    let q_hi = (q3 << 16) | q2;
    let q_lo = (q1 << 16) | q0;
    let q = ((q_hi as u64) << 32) | (q_lo as u64);
    (q, r0 as u16)
}

/// Returns the quotient `n / d` using 32-bit chunked division.
#[inline(always)]
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    div_rem_u64_by_u16(n, d).0
}

/// Converts signed nanoseconds to microseconds truncated toward zero without 64-bit division.
///
/// Handles `i64::MIN` safely because `i64::MIN.unsigned_abs() / 1_000` fits in `i64`.
const fn ns_to_us_i64(ns: i64) -> i64 {
    let mag = div_u64_by_u16(ns.unsigned_abs(), 1_000) as i64;
    if ns < 0 { -mag } else { mag }
}

const fn opt_ns_to_us_i64(ns: Option<i64>) -> Option<i64> {
    match ns {
        Some(v) => Some(ns_to_us_i64(v)),
        None => None,
    }
}

const fn clamp_timeout_ms(timeout_ms: u32) -> u32 {
    if timeout_ms == 0 { 1 } else { timeout_ms }
}

const fn hex_nibble(n: u8) -> u8 {
    let v = n & 0x0F;
    if v < 10 { b'0' + v } else { b'a' + (v - 10) }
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

/// Latest health state observed for one remote LAN peer stored inline in [`LanHealthPeerTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LanHealthPeerEntry {
    /// Source Ethernet MAC address of the peer.
    pub mac: MacAddr,
    /// Peer IPv4 address (`beacon.active_ip`, or the UDP frame `src_ip` when absent).
    pub ip: Ipv4Addr,
    /// Last reported operational health verdict.
    pub verdict: LanHealthVerdict,
    /// Bitmask of active `LAN_SUBSYSTEM_*` flags reported by the peer.
    pub active_subsystems: u16,
    /// IPv4 address manager mode reported by the peer.
    pub auto_ip_mode: AutoIpMode,
    /// `true` when the peer reported carrier up.
    pub link_up: bool,
    /// `true` when the peer reported graceful shutdown in progress.
    pub shutting_down: bool,
    /// `true` when the peer reported an active RFC 5227 ACD conflict.
    pub acd_conflicted: bool,
    /// `true` when the peer reported a locked PTPv2 slave clock.
    pub ptp_locked: bool,
    /// Latest reported PTPv2 `offsetFromMaster` in microseconds (truncated toward zero).
    pub ptp_offset_us: Option<i64>,
    /// Latest reported PTPv2 `meanPathDelay` in microseconds (truncated toward zero).
    pub ptp_mean_path_delay_us: Option<i64>,
    /// Number of active ARP neighbors reported by the peer.
    pub arp_neighbors: u16,
    /// Number of active discovered mDNS peers reported by the peer.
    pub mdns_peers: u16,
    /// Number of active LLDP neighbors reported by the peer.
    pub lldp_neighbors: u16,
    /// Number of joined IGMPv2 multicast groups reported by the peer.
    pub igmp_groups: u16,
    /// Total RFC 5227 address conflicts reported by the peer.
    pub acd_conflicts: u16,
    /// Total RFC 5227 conflict retreats reported by the peer.
    pub acd_retreats: u16,
    /// Total ACL denials reported by the peer.
    pub acl_denied: u16,
    /// Total malformed frames reported by the peer.
    pub malformed_frames: u16,
    /// Total Wake-on-LAN matches reported by the peer.
    pub wol_wakes_matched: u16,
    /// Total PTPv2 clock sample updates reported by the peer.
    pub ptp_clock_updates: u32,
    /// Peer-side monotonic timestamp in milliseconds when the beacon snapshot was captured.
    pub captured_ms: u64,
    /// Local monotonic timestamp in milliseconds when the latest beacon from this peer arrived.
    pub last_seen_ms: u32,
    /// Saturating count of valid health beacons ingested from this peer while resident in the table.
    pub beacons_received: u32,
}

impl LanHealthPeerEntry {
    const fn from_beacon(
        mac: MacAddr,
        src_ip: Ipv4Addr,
        beacon: &LanHealthBeacon,
        now_ms: u32,
        beacons_received: u32,
    ) -> Self {
        let ip = match beacon.active_ip {
            Some(active) => active,
            None => src_ip,
        };
        Self {
            mac,
            ip,
            verdict: beacon.verdict,
            active_subsystems: beacon.active_subsystems,
            auto_ip_mode: beacon.auto_ip_mode,
            link_up: beacon.link_up,
            shutting_down: beacon.shutting_down,
            acd_conflicted: beacon.acd_conflicted,
            ptp_locked: beacon.ptp_locked,
            ptp_offset_us: opt_ns_to_us_i64(beacon.ptp_offset_ns),
            ptp_mean_path_delay_us: opt_ns_to_us_i64(beacon.ptp_mean_path_delay_ns),
            arp_neighbors: beacon.arp_neighbors,
            mdns_peers: beacon.mdns_peers,
            lldp_neighbors: beacon.lldp_neighbors,
            igmp_groups: beacon.igmp_groups,
            acd_conflicts: beacon.acd_conflicts,
            acd_retreats: beacon.acd_retreats,
            acl_denied: beacon.acl_denied,
            malformed_frames: beacon.malformed_frames,
            wol_wakes_matched: beacon.wol_wakes_matched,
            ptp_clock_updates: beacon.ptp_clock_updates,
            captured_ms: beacon.captured_ms,
            last_seen_ms: now_ms,
            beacons_received,
        }
    }

    /// Returns the elapsed age in milliseconds since [`Self::last_seen_ms`] using wrap-safe
    /// 32-bit subtraction.
    pub const fn age_ms(&self, now_ms: u32) -> u32 {
        now_ms.wrapping_sub(self.last_seen_ms)
    }

    /// Returns `true` when this peer has not been heard from for at least `stale_timeout_ms`.
    pub const fn is_stale(&self, now_ms: u32, stale_timeout_ms: u32) -> bool {
        self.age_ms(now_ms) >= stale_timeout_ms
    }

    /// Returns `true` when this peer has not been heard from for at least `expire_timeout_ms`.
    pub const fn is_expired(&self, now_ms: u32, expire_timeout_ms: u32) -> bool {
        self.age_ms(now_ms) >= expire_timeout_ms
    }
}

/// Outcome of ingesting a decoded peer health beacon into [`LanHealthPeerTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LanHealthPeerUpdate {
    /// New peer inserted into a free slot.
    Inserted(usize),
    /// Existing peer refreshed in place.
    Updated(usize),
    /// Table was full; the oldest live peer was evicted to make room.
    Evicted {
        /// Slot index assigned to the incoming peer.
        slot: usize,
        /// Ethernet MAC address of the evicted peer.
        evicted_mac: MacAddr,
    },
}

/// Aggregated fleet health summary across all non-expired peers in [`LanHealthPeerTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LanHealthFleetSummary {
    /// Total non-expired peers currently tracked.
    pub total_peers: u16,
    /// Non-expired, non-stale peers reporting [`LanHealthVerdict::Ready`].
    pub ready_peers: u16,
    /// Non-expired, non-stale peers reporting [`LanHealthVerdict::Degraded`].
    pub degraded_peers: u16,
    /// Non-expired, non-stale peers reporting [`LanHealthVerdict::Faulted`].
    pub faulted_peers: u16,
    /// Non-expired peers whose age meets or exceeds `stale_timeout_ms`.
    pub stale_peers: u16,
    /// Non-expired peers reporting a locked PTPv2 slave clock.
    pub ptp_locked_peers: u16,
    /// Saturating sum of `acd_conflicts` across non-expired peers.
    pub total_acd_conflicts: u32,
    /// Saturating sum of `acl_denied` across non-expired peers.
    pub total_acl_denied: u32,
    /// Saturating sum of `malformed_frames` across non-expired peers.
    pub total_malformed_frames: u32,
    /// Maximum absolute PTPv2 clock offset in microseconds across non-expired peers (`0` when no
    /// peer reports a PTP offset).
    pub max_abs_ptp_offset_us: u64,
}

impl LanHealthFleetSummary {
    /// Returns a zeroed fleet summary usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            total_peers: 0,
            ready_peers: 0,
            degraded_peers: 0,
            faulted_peers: 0,
            stale_peers: 0,
            ptp_locked_peers: 0,
            total_acd_conflicts: 0,
            total_acl_denied: 0,
            total_malformed_frames: 0,
            max_abs_ptp_offset_us: 0,
        }
    }
}

/// Saturating ingest and lifecycle statistics for [`LanHealthPeerTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct LanHealthPeerTableStats {
    /// Total valid `"NLH1"` beacons ingested into the table.
    pub beacons_ingested: u32,
    /// Total payloads rejected by [`decode_lan_health_beacon`].
    pub malformed_beacons: u32,
    /// Total live peers evicted because the table was full.
    pub peers_evicted: u32,
    /// Total peers pruned because they reached `expire_timeout_ms`.
    pub peers_expired: u32,
}

impl LanHealthPeerTableStats {
    /// Returns zeroed table statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            beacons_ingested: 0,
            malformed_beacons: 0,
            peers_evicted: 0,
            peers_expired: 0,
        }
    }
}

/// Fixed-capacity zero-allocation table of remote LAN peer health beacons.
///
/// Tracks up to `MAX_PEERS` peers keyed by Ethernet MAC address, ages entries with wrap-safe
/// 32-bit millisecond timestamps, prunes expired entries before eviction, and evicts the oldest
/// live entry (breaking ties toward the lowest slot index) when full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanHealthPeerTable<const MAX_PEERS: usize = DEFAULT_LAN_HEALTH_MAX_PEERS> {
    slots: [Option<LanHealthPeerEntry>; MAX_PEERS],
    stale_timeout_ms: u32,
    expire_timeout_ms: u32,
    stats: LanHealthPeerTableStats,
}

impl<const MAX_PEERS: usize> LanHealthPeerTable<MAX_PEERS> {
    /// Creates an empty peer health table using [`DEFAULT_LAN_HEALTH_PEER_STALE_MS`] and
    /// [`DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS`].
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_PEERS],
            stale_timeout_ms: DEFAULT_LAN_HEALTH_PEER_STALE_MS,
            expire_timeout_ms: DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS,
            stats: LanHealthPeerTableStats::zero(),
        }
    }

    /// Configures the staleness timeout in milliseconds (`0` is clamped to `1`).
    pub const fn with_stale_timeout_ms(mut self, timeout_ms: u32) -> Self {
        self.stale_timeout_ms = clamp_timeout_ms(timeout_ms);
        self
    }

    /// Configures the expiry timeout in milliseconds (`0` is clamped to `1`).
    pub const fn with_expire_timeout_ms(mut self, timeout_ms: u32) -> Self {
        self.expire_timeout_ms = clamp_timeout_ms(timeout_ms);
        self
    }

    /// Returns the fixed maximum number of peer slots (`MAX_PEERS`).
    pub const fn capacity(&self) -> usize {
        MAX_PEERS
    }

    /// Returns the configured peer staleness timeout in milliseconds.
    pub const fn stale_timeout_ms(&self) -> u32 {
        self.stale_timeout_ms
    }

    /// Returns the configured peer expiry timeout in milliseconds.
    pub const fn expire_timeout_ms(&self) -> u32 {
        self.expire_timeout_ms
    }

    /// Returns a copy of cumulative ingest and lifecycle statistics.
    pub const fn stats(&self) -> LanHealthPeerTableStats {
        self.stats
    }

    /// Removes all peer entries from the table without resetting cumulative statistics.
    pub fn clear(&mut self) {
        self.slots = [None; MAX_PEERS];
    }

    /// Removes every slot whose peer has reached `expire_timeout_ms` at `now_ms`, updating
    /// [`LanHealthPeerTableStats::peers_expired`] and returning the number of peers pruned.
    pub fn prune(&mut self, now_ms: u32) -> usize {
        let mut pruned = 0usize;
        for slot in &mut self.slots {
            if let Some(entry) = slot
                && entry.is_expired(now_ms, self.expire_timeout_ms)
            {
                *slot = None;
                pruned += 1;
                self.stats.peers_expired = self.stats.peers_expired.saturating_add(1);
            }
        }
        pruned
    }

    /// Ingests an already decoded [`LanHealthBeacon`] from `(src_mac, src_ip)` at `now_ms`.
    ///
    /// Prunes expired slots first. Returns `Err(Status::NO_MEMORY)` when `MAX_PEERS == 0`.
    /// Existing peers are updated in place with `beacons_received` incremented; otherwise the
    /// first free slot is used, or the oldest live entry (strictly largest wrap-safe age,
    /// tie-breaking on lowest slot index) is evicted.
    pub fn ingest_beacon(
        &mut self,
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        beacon: &LanHealthBeacon,
        now_ms: u32,
    ) -> Result<LanHealthPeerUpdate> {
        self.prune(now_ms);
        if MAX_PEERS == 0 {
            return Err(Status::NO_MEMORY);
        }

        let mut first_empty: Option<usize> = None;
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            match slot {
                Some(existing) if existing.mac == src_mac => {
                    let count = existing.beacons_received.saturating_add(1);
                    *slot = Some(LanHealthPeerEntry::from_beacon(
                        src_mac, src_ip, beacon, now_ms, count,
                    ));
                    self.stats.beacons_ingested = self.stats.beacons_ingested.saturating_add(1);
                    return Ok(LanHealthPeerUpdate::Updated(idx));
                }
                None if first_empty.is_none() => {
                    first_empty = Some(idx);
                }
                _ => {}
            }
        }

        if let Some(idx) = first_empty {
            self.slots[idx] = Some(LanHealthPeerEntry::from_beacon(
                src_mac, src_ip, beacon, now_ms, 1,
            ));
            self.stats.beacons_ingested = self.stats.beacons_ingested.saturating_add(1);
            return Ok(LanHealthPeerUpdate::Inserted(idx));
        }

        let mut victim_slot = 0usize;
        let mut victim_age = 0u32;
        let mut victim_mac = MacAddr::ZERO;
        let mut have_victim = false;
        for (idx, slot) in self.slots.iter().enumerate() {
            if let Some(entry) = slot {
                let age = entry.age_ms(now_ms);
                if !have_victim || age > victim_age {
                    victim_slot = idx;
                    victim_age = age;
                    victim_mac = entry.mac;
                    have_victim = true;
                }
            }
        }

        self.slots[victim_slot] = Some(LanHealthPeerEntry::from_beacon(
            src_mac, src_ip, beacon, now_ms, 1,
        ));
        self.stats.peers_evicted = self.stats.peers_evicted.saturating_add(1);
        self.stats.beacons_ingested = self.stats.beacons_ingested.saturating_add(1);
        Ok(LanHealthPeerUpdate::Evicted {
            slot: victim_slot,
            evicted_mac: victim_mac,
        })
    }

    /// Decodes an untrusted `"NLH1"` UDP payload and ingests it from `(src_mac, src_ip)` at
    /// `now_ms`.
    ///
    /// Increments [`LanHealthPeerTableStats::malformed_beacons`] and returns the decode error when
    /// [`decode_lan_health_beacon`] rejects `payload`.
    pub fn ingest_payload(
        &mut self,
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        payload: &[u8],
        now_ms: u32,
    ) -> Result<LanHealthPeerUpdate> {
        let beacon = match decode_lan_health_beacon(payload) {
            Ok(beacon) => beacon,
            Err(err) => {
                self.stats.malformed_beacons = self.stats.malformed_beacons.saturating_add(1);
                return Err(err);
            }
        };
        self.ingest_beacon(src_mac, src_ip, &beacon, now_ms)
    }

    /// Ingests a validated [`ReceivedBeacon`] returned by [`UdpBroadcastBeaconRx`] at `now_ms`.
    pub fn ingest_received_beacon(
        &mut self,
        received: &ReceivedBeacon<'_>,
        now_ms: u32,
    ) -> Result<LanHealthPeerUpdate> {
        self.ingest_payload(received.src_mac, received.src_ip, received.payload, now_ms)
    }

    /// Passes one raw Ethernet II frame through `rx` and ingests its decoded `"NLH1"` health
    /// beacon at `now_ms`.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when `rx` rejects or ignores the frame, or forwards any
    /// decode or capacity error from [`Self::ingest_received_beacon`].
    pub fn ingest_ethernet_frame(
        &mut self,
        rx: &mut UdpBroadcastBeaconRx,
        frame: &[u8],
        now_ms: u32,
    ) -> Result<LanHealthPeerUpdate> {
        let Some(received) = rx.ingest_ethernet_frame(frame, now_ms) else {
            return Err(Status::NOT_FOUND);
        };
        self.ingest_received_beacon(&received, now_ms)
    }

    /// Looks up a non-expired peer by Ethernet MAC address at `now_ms`.
    pub fn get_by_mac(&self, mac: MacAddr, now_ms: u32) -> Option<&LanHealthPeerEntry> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && entry.mac == mac
                && !entry.is_expired(now_ms, self.expire_timeout_ms)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Looks up the first non-expired peer matching `ip` at `now_ms`.
    pub fn get_by_ip(&self, ip: Ipv4Addr, now_ms: u32) -> Option<&LanHealthPeerEntry> {
        for slot in &self.slots {
            if let Some(entry) = slot
                && entry.ip == ip
                && !entry.is_expired(now_ms, self.expire_timeout_ms)
            {
                return Some(entry);
            }
        }
        None
    }

    /// Returns the number of non-expired peers currently in the table at `now_ms`.
    pub fn active_count(&self, now_ms: u32) -> usize {
        let mut count = 0usize;
        for slot in &self.slots {
            if let Some(entry) = slot
                && !entry.is_expired(now_ms, self.expire_timeout_ms)
            {
                count += 1;
            }
        }
        count
    }

    /// Returns the raw entry stored at `slot`, if occupied and in bounds.
    pub fn entry_at(&self, slot: usize) -> Option<&LanHealthPeerEntry> {
        self.slots.get(slot).and_then(Option::as_ref)
    }

    /// Computes a [`LanHealthFleetSummary`] over all non-expired peers at `now_ms`.
    pub fn fleet_summary(&self, now_ms: u32) -> LanHealthFleetSummary {
        let mut summary = LanHealthFleetSummary::zero();
        for slot in &self.slots {
            let Some(entry) = slot else {
                continue;
            };
            if entry.is_expired(now_ms, self.expire_timeout_ms) {
                continue;
            }

            summary.total_peers = summary.total_peers.saturating_add(1);
            if entry.is_stale(now_ms, self.stale_timeout_ms) {
                summary.stale_peers = summary.stale_peers.saturating_add(1);
            } else {
                match entry.verdict {
                    LanHealthVerdict::Ready => {
                        summary.ready_peers = summary.ready_peers.saturating_add(1);
                    }
                    LanHealthVerdict::Degraded => {
                        summary.degraded_peers = summary.degraded_peers.saturating_add(1);
                    }
                    LanHealthVerdict::Faulted => {
                        summary.faulted_peers = summary.faulted_peers.saturating_add(1);
                    }
                }
            }

            if entry.ptp_locked {
                summary.ptp_locked_peers = summary.ptp_locked_peers.saturating_add(1);
            }
            summary.total_acd_conflicts = summary
                .total_acd_conflicts
                .saturating_add(u32::from(entry.acd_conflicts));
            summary.total_acl_denied = summary
                .total_acl_denied
                .saturating_add(u32::from(entry.acl_denied));
            summary.total_malformed_frames = summary
                .total_malformed_frames
                .saturating_add(u32::from(entry.malformed_frames));
            if let Some(offset_us) = entry.ptp_offset_us {
                let abs_offset = offset_us.unsigned_abs();
                if abs_offset > summary.max_abs_ptp_offset_us {
                    summary.max_abs_ptp_offset_us = abs_offset;
                }
            }
        }
        summary
    }
}

impl<const MAX_PEERS: usize> Default for LanHealthPeerTable<MAX_PEERS> {
    fn default() -> Self {
        Self::new()
    }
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
            let (q, r) = div_rem_u64_by_u16(v, 10);
            i -= 1;
            digits[i] = b'0' + r as u8;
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

    fn push_ipv4(&mut self, ip: Ipv4Addr) -> Result<()> {
        let o = ip.octets();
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

    fn push_mac(&mut self, mac: MacAddr) -> Result<()> {
        let o = mac.octets();
        let mut out = [0u8; 19];
        out[0] = b'"';
        let mut i = 0usize;
        while i < 6 {
            let base = 1 + i * 3;
            out[base] = hex_nibble(o[i] >> 4);
            out[base + 1] = hex_nibble(o[i]);
            if i < 5 {
                out[base + 2] = b':';
            }
            i += 1;
        }
        out[18] = b'"';
        self.push_bytes(&out)
    }
}

/// Serializes the active (non-expired) peers and fleet summary of `table` at `now_ms` into a
/// compact `/v1/net/peers` JSON object inside `out` without heap allocation, `core::fmt`,
/// floating-point math, or 64-bit division.
///
/// Returns the number of UTF-8 JSON bytes written on success, or `Err(Status::BUFFER_TOO_SMALL)`
/// if `out` cannot hold the entire object. A buffer of
/// `LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + MAX_PEERS * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN` bytes
/// always suffices.
pub fn write_lan_health_peers_json<const MAX_PEERS: usize>(
    table: &LanHealthPeerTable<MAX_PEERS>,
    now_ms: u32,
    out: &mut [u8],
) -> Result<usize> {
    let summary = table.fleet_summary(now_ms);
    let mut w = JsonBuf::new(out);

    w.push_bytes(b"{\"now_ms\":")?;
    w.push_u32(now_ms)?;
    w.push_bytes(b",\"summary\":{\"total\":")?;
    w.push_u32(u32::from(summary.total_peers))?;
    w.push_bytes(b",\"ready\":")?;
    w.push_u32(u32::from(summary.ready_peers))?;
    w.push_bytes(b",\"degraded\":")?;
    w.push_u32(u32::from(summary.degraded_peers))?;
    w.push_bytes(b",\"faulted\":")?;
    w.push_u32(u32::from(summary.faulted_peers))?;
    w.push_bytes(b",\"stale\":")?;
    w.push_u32(u32::from(summary.stale_peers))?;
    w.push_bytes(b",\"ptp_locked\":")?;
    w.push_u32(u32::from(summary.ptp_locked_peers))?;
    w.push_bytes(b",\"acd_conflicts\":")?;
    w.push_u32(summary.total_acd_conflicts)?;
    w.push_bytes(b",\"acl_denied\":")?;
    w.push_u32(summary.total_acl_denied)?;
    w.push_bytes(b",\"malformed\":")?;
    w.push_u32(summary.total_malformed_frames)?;
    w.push_bytes(b",\"max_abs_ptp_offset_us\":")?;
    w.push_u64(summary.max_abs_ptp_offset_us)?;
    w.push_bytes(b"},\"peers\":[")?;

    let mut written = 0usize;
    for slot in &table.slots {
        let Some(entry) = slot else {
            continue;
        };
        if entry.is_expired(now_ms, table.expire_timeout_ms) {
            continue;
        }
        if written > 0 {
            w.push_byte(b',')?;
        }
        written += 1;

        w.push_bytes(b"{\"mac\":")?;
        w.push_mac(entry.mac)?;
        w.push_bytes(b",\"ip\":")?;
        w.push_ipv4(entry.ip)?;
        w.push_bytes(b",\"verdict\":")?;
        w.push_str_quoted(entry.verdict.as_str())?;
        w.push_bytes(b",\"stale\":")?;
        w.push_bool(entry.is_stale(now_ms, table.stale_timeout_ms))?;
        w.push_bytes(b",\"link_up\":")?;
        w.push_bool(entry.link_up)?;
        w.push_bytes(b",\"shutting_down\":")?;
        w.push_bool(entry.shutting_down)?;
        w.push_bytes(b",\"acd_conflicted\":")?;
        w.push_bool(entry.acd_conflicted)?;
        w.push_bytes(b",\"auto_ip_mode\":")?;
        w.push_str_quoted(auto_ip_mode_str(entry.auto_ip_mode))?;
        w.push_bytes(b",\"active_subsystems\":")?;
        w.push_u32(u32::from(entry.active_subsystems))?;
        w.push_bytes(b",\"ptp_locked\":")?;
        w.push_bool(entry.ptp_locked)?;
        w.push_bytes(b",\"ptp_offset_us\":")?;
        w.push_opt_i64(entry.ptp_offset_us)?;
        w.push_bytes(b",\"ptp_mean_path_delay_us\":")?;
        w.push_opt_i64(entry.ptp_mean_path_delay_us)?;
        w.push_bytes(b",\"ptp_clock_updates\":")?;
        w.push_u32(entry.ptp_clock_updates)?;
        w.push_bytes(b",\"acd_conflicts\":")?;
        w.push_u32(u32::from(entry.acd_conflicts))?;
        w.push_bytes(b",\"acd_retreats\":")?;
        w.push_u32(u32::from(entry.acd_retreats))?;
        w.push_bytes(b",\"acl_denied\":")?;
        w.push_u32(u32::from(entry.acl_denied))?;
        w.push_bytes(b",\"malformed_frames\":")?;
        w.push_u32(u32::from(entry.malformed_frames))?;
        w.push_bytes(b",\"captured_ms\":")?;
        w.push_u64(entry.captured_ms)?;
        w.push_bytes(b",\"age_ms\":")?;
        w.push_u32(entry.age_ms(now_ms))?;
        w.push_bytes(b",\"beacons_received\":")?;
        w.push_u32(entry.beacons_received)?;
        w.push_byte(b'}')?;
    }

    w.push_bytes(b"]}")?;
    Ok(w.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dhcpv4_client::Dhcpv4Lease;
    use crate::frame::{UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp};
    use crate::health::{
        LAN_HEALTH_BEACON_LEN, LAN_HEALTH_BEACON_MAGIC, LAN_SUBSYSTEM_ARP, LAN_SUBSYSTEM_AUTO_IP,
        LAN_SUBSYSTEM_ICMP, LAN_SUBSYSTEM_MDNS, LAN_SUBSYSTEM_PTP, encode_lan_health_beacon,
    };
    use crate::lan_stack::{LanServiceStack, LanStackAction};
    use crate::mdns::MdnsServiceConfig;
    use crate::udp_beacon::{BeaconTarget, UdpBroadcastBeacon, build_udp_beacon_frame};
    use crate::{
        DHCPV4_CLIENT_PORT, DHCPV4_MIN_REPLY_LEN, DHCPV4_SERVER_PORT, Dhcpv4OfferConfig,
        handle_dhcpv4_request,
    };

    const MAC_A: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x01]);
    const MAC_B: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x02]);
    const MAC_C: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x03]);
    const MAC_D: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x04]);
    const MAC_E: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0x05]);

    const IP_A: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 10);
    const IP_B: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 20);
    const IP_C: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 30);
    const IP_D: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 40);
    const IP_E: Ipv4Addr = Ipv4Addr::new(192, 168, 50, 50);

    const fn sample_lease(ip: Ipv4Addr) -> Dhcpv4Lease {
        Dhcpv4Lease {
            assigned_ip: ip,
            server_ip: Ipv4Addr::new(192, 168, 50, 1),
            subnet_mask: Ipv4Addr::new(255, 255, 255, 0),
            router: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: None,
            lease_secs: 3_600,
            obtained_ms: 0,
            t1_renew_ms: 0,
            t2_rebind_ms: 0,
            expires_ms: 0,
        }
    }

    const fn ready_beacon(
        ip: Ipv4Addr,
        captured_ms: u64,
        offset_ns: Option<i64>,
    ) -> LanHealthBeacon {
        let mut b = LanHealthBeacon::zero();
        b.captured_ms = captured_ms;
        b.verdict = LanHealthVerdict::Ready;
        b.active_subsystems = LAN_SUBSYSTEM_AUTO_IP
            | LAN_SUBSYSTEM_ARP
            | LAN_SUBSYSTEM_ICMP
            | LAN_SUBSYSTEM_MDNS
            | LAN_SUBSYSTEM_PTP;
        b.link_up = true;
        b.active_ip = Some(ip);
        b.auto_ip_mode = AutoIpMode::DhcpBound(sample_lease(ip));
        b.ptp_locked = offset_ns.is_some();
        b.ptp_offset_ns = offset_ns;
        b.ptp_mean_path_delay_ns = if offset_ns.is_some() {
            Some(9_500)
        } else {
            None
        };
        b.ptp_clock_updates = 42;
        b
    }

    #[test]
    fn const_construction_defaults_clamping_and_zero_capacity() {
        const TABLE: LanHealthPeerTable = LanHealthPeerTable::new();
        const CLAMPED: LanHealthPeerTable<2> = LanHealthPeerTable::new()
            .with_stale_timeout_ms(0)
            .with_expire_timeout_ms(0);
        const SUMMARY: LanHealthFleetSummary = LanHealthFleetSummary::zero();
        const STATS: LanHealthPeerTableStats = LanHealthPeerTableStats::zero();

        assert_eq!(TABLE.capacity(), DEFAULT_LAN_HEALTH_MAX_PEERS);
        assert_eq!(TABLE.stale_timeout_ms(), DEFAULT_LAN_HEALTH_PEER_STALE_MS);
        assert_eq!(TABLE.expire_timeout_ms(), DEFAULT_LAN_HEALTH_PEER_EXPIRE_MS);
        assert_eq!(TABLE, LanHealthPeerTable::default());
        assert_eq!(TABLE.stats(), STATS);
        assert_eq!(STATS, LanHealthPeerTableStats::default());
        assert_eq!(SUMMARY, LanHealthFleetSummary::default());
        assert_eq!(CLAMPED.stale_timeout_ms(), 1);
        assert_eq!(CLAMPED.expire_timeout_ms(), 1);

        // Verify ns -> us conversion without 64-bit division, including i64::MIN / i64::MAX.
        assert_eq!(ns_to_us_i64(0), 0);
        assert_eq!(ns_to_us_i64(999), 0);
        assert_eq!(ns_to_us_i64(-999), 0);
        assert_eq!(ns_to_us_i64(1_000), 1);
        assert_eq!(ns_to_us_i64(-1_999), -1);
        assert_eq!(ns_to_us_i64(-42_500), -42);
        assert_eq!(ns_to_us_i64(i64::MAX), 9_223_372_036_854_775);
        assert_eq!(ns_to_us_i64(i64::MIN), -9_223_372_036_854_775);

        // Zero-capacity table rejects inserts cleanly.
        let mut zero_cap: LanHealthPeerTable<0> = LanHealthPeerTable::new();
        let beacon = ready_beacon(IP_A, 1_000, Some(12_000));
        assert_eq!(
            zero_cap.ingest_beacon(MAC_A, IP_A, &beacon, 100),
            Err(Status::NO_MEMORY)
        );
        assert_eq!(zero_cap.active_count(100), 0);
        assert_eq!(zero_cap.entry_at(0), None);
        assert_eq!(zero_cap.stats().beacons_ingested, 0);
    }

    #[test]
    fn ingest_update_in_place_and_deterministic_oldest_eviction() {
        let mut table: LanHealthPeerTable<3> = LanHealthPeerTable::new();

        // Beacon without active_ip falls back to UDP src_ip.
        let mut no_ip_beacon = LanHealthBeacon::zero();
        no_ip_beacon.captured_ms = 50;
        assert_eq!(
            table.ingest_beacon(MAC_A, IP_A, &no_ip_beacon, 100),
            Ok(LanHealthPeerUpdate::Inserted(0))
        );
        let entry_a = table.get_by_mac(MAC_A, 100).unwrap();
        assert_eq!(entry_a.ip, IP_A);
        assert_eq!(entry_a.beacons_received, 1);
        assert_eq!(table.get_by_ip(IP_A, 100), Some(entry_a));

        // Update MAC_A in place at t=100; beacons_received increments to 2.
        let b_a2 = ready_beacon(IP_A, 120, Some(-15_900));
        assert_eq!(
            table.ingest_beacon(MAC_A, Ipv4Addr::new(10, 0, 0, 1), &b_a2, 100),
            Ok(LanHealthPeerUpdate::Updated(0))
        );
        let entry_a2 = table.entry_at(0).unwrap();
        assert_eq!(entry_a2.ip, IP_A);
        assert_eq!(entry_a2.beacons_received, 2);
        assert_eq!(entry_a2.ptp_offset_us, Some(-15));
        assert_eq!(entry_a2.ptp_mean_path_delay_us, Some(9));

        // Insert MAC_B at t=100 (ties age with MAC_A) and MAC_C at t=150 (younger).
        let b_b = ready_beacon(IP_B, 130, Some(5_000));
        let b_c = ready_beacon(IP_C, 150, Some(2_000));
        assert_eq!(
            table.ingest_beacon(MAC_B, IP_B, &b_b, 100),
            Ok(LanHealthPeerUpdate::Inserted(1))
        );
        assert_eq!(
            table.ingest_beacon(MAC_C, IP_C, &b_c, 150),
            Ok(LanHealthPeerUpdate::Inserted(2))
        );
        assert_eq!(table.active_count(200), 3);

        // Table is full; MAC_A (slot 0) and MAC_B (slot 1) tie for oldest age (100 ms).
        // Tie-break evicts lowest slot index (slot 0 -> MAC_A).
        let b_d = ready_beacon(IP_D, 200, Some(1_000));
        assert_eq!(
            table.ingest_beacon(MAC_D, IP_D, &b_d, 200),
            Ok(LanHealthPeerUpdate::Evicted {
                slot: 0,
                evicted_mac: MAC_A,
            })
        );
        assert_eq!(table.get_by_mac(MAC_A, 200), None);
        assert_eq!(table.entry_at(0).unwrap().mac, MAC_D);
        assert_eq!(table.entry_at(0).unwrap().beacons_received, 1);

        // Next eviction chooses MAC_B (slot 1, age 150 ms) over MAC_C (100 ms) and MAC_D (50 ms).
        assert_eq!(
            table.ingest_beacon(MAC_A, IP_A, &b_a2, 250),
            Ok(LanHealthPeerUpdate::Evicted {
                slot: 1,
                evicted_mac: MAC_B,
            })
        );
        assert_eq!(table.entry_at(1).unwrap().mac, MAC_A);
        assert_eq!(table.stats().beacons_ingested, 6);
        assert_eq!(table.stats().peers_evicted, 2);

        table.clear();
        assert_eq!(table.active_count(250), 0);
        assert_eq!(table.entry_at(0), None);
        assert_eq!(table.entry_at(99), None);
    }

    #[test]
    fn wrap_safe_stale_classification_fleet_summary_and_expiry_pruning() {
        let mut table: LanHealthPeerTable<4> = LanHealthPeerTable::new()
            .with_stale_timeout_ms(5_000)
            .with_expire_timeout_ms(15_000);

        // Place peers near u32::MAX so evaluation crosses the 32-bit wrap boundary.
        let t0 = u32::MAX - 2_000;

        // Peer A: Ready, PTP locked, negative offset (-250 us), seen at t0.
        let mut b_a = ready_beacon(IP_A, 10_000, Some(-250_400));
        b_a.acd_conflicts = 1;
        b_a.acl_denied = 2;
        b_a.malformed_frames = 3;
        table.ingest_beacon(MAC_A, IP_A, &b_a, t0).unwrap();

        // Peer B: Degraded, PTP unlocked, positive offset (+90 us), seen at t0 + 1_000.
        let mut b_b = ready_beacon(IP_B, 11_000, Some(90_000));
        b_b.verdict = LanHealthVerdict::Degraded;
        b_b.ptp_locked = false;
        b_b.acd_conflicts = 4;
        b_b.acl_denied = 5;
        b_b.malformed_frames = 6;
        table
            .ingest_beacon(MAC_B, IP_B, &b_b, t0.wrapping_add(1_000))
            .unwrap();

        // Peer C: Faulted, no PTP offset, seen at t0 + 4_000 (after wrap!).
        let mut b_c = LanHealthBeacon::zero();
        b_c.captured_ms = 14_000;
        b_c.verdict = LanHealthVerdict::Faulted;
        b_c.malformed_frames = 1;
        table
            .ingest_beacon(MAC_C, IP_C, &b_c, t0.wrapping_add(4_000))
            .unwrap();

        // At t0 + 4_500: all three are fresh (ages: 4_500, 3_500, 500).
        let t_fresh = t0.wrapping_add(4_500);
        assert_eq!(table.active_count(t_fresh), 3);
        assert_eq!(
            table.fleet_summary(t_fresh),
            LanHealthFleetSummary {
                total_peers: 3,
                ready_peers: 1,
                degraded_peers: 1,
                faulted_peers: 1,
                stale_peers: 0,
                ptp_locked_peers: 1,
                total_acd_conflicts: 5,
                total_acl_denied: 7,
                total_malformed_frames: 10,
                max_abs_ptp_offset_us: 250,
            }
        );

        // At t0 + 5_500: Peer A is stale (age 5_500 >= 5_000), B (4_500) and C (1_500) are fresh.
        let t_stale = t0.wrapping_add(5_500);
        assert!(
            table
                .get_by_mac(MAC_A, t_stale)
                .unwrap()
                .is_stale(t_stale, 5_000)
        );
        assert_eq!(
            table.fleet_summary(t_stale),
            LanHealthFleetSummary {
                total_peers: 3,
                ready_peers: 0,
                degraded_peers: 1,
                faulted_peers: 1,
                stale_peers: 1,
                ptp_locked_peers: 1,
                total_acd_conflicts: 5,
                total_acl_denied: 7,
                total_malformed_frames: 10,
                max_abs_ptp_offset_us: 250,
            }
        );

        // At t0 + 15_500: Peer A is expired (15_500 >= 15_000), B is stale (14_500), and C is
        // stale (11_500).
        let t_exp = t0.wrapping_add(15_500);
        assert_eq!(table.get_by_mac(MAC_A, t_exp), None);
        assert_eq!(table.active_count(t_exp), 2);
        assert_eq!(
            table.fleet_summary(t_exp),
            LanHealthFleetSummary {
                total_peers: 2,
                ready_peers: 0,
                degraded_peers: 0,
                faulted_peers: 0,
                stale_peers: 2,
                ptp_locked_peers: 0,
                total_acd_conflicts: 4,
                total_acl_denied: 5,
                total_malformed_frames: 7,
                max_abs_ptp_offset_us: 90,
            }
        );

        // Explicit prune removes expired Peer A and increments peers_expired.
        assert_eq!(table.prune(t_exp), 1);
        assert_eq!(table.stats().peers_expired, 1);
        assert_eq!(table.entry_at(0), None);

        // Inserting MAC_D reuses the pruned slot 0 cleanly.
        assert_eq!(
            table.ingest_beacon(MAC_D, IP_D, &b_a, t_exp),
            Ok(LanHealthPeerUpdate::Inserted(0))
        );
    }

    #[test]
    fn end_to_end_lan_stack_beacon_tx_rx_and_malformed_rejection() {
        let dev_mac = MAC_A;
        let server_mac = MacAddr::new([0x02, 0x00, 0x00, 0x00, 0x00, 0x01]);
        let server_ip = Ipv4Addr::new(192, 168, 50, 1);
        let offered_ip = IP_A;
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let beacon_port = 5_930u16;

        let svc = MdnsServiceConfig::new("node-peer-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED);
        let bcn_tx =
            UdpBroadcastBeacon::broadcast(dev_mac, Ipv4Addr::UNSPECIFIED, beacon_port, 1_000);
        let mut stack: LanServiceStack<'_, 2, 4> =
            LanServiceStack::new(dev_mac, svc).with_beacon_tx(bcn_tx);

        // Bind DHCPv4 so the stack has an active IP and Ready verdict.
        let mut out_buf = [0u8; 512];
        let mut dhcp_reply = [0u8; DHCPV4_MIN_REPLY_LEN];
        let mut server_frame = [0u8; 512];
        let mut req_frame = [0u8; 512];
        let server_cfg = Dhcpv4OfferConfig::new(server_ip, offered_ip, mask, Some(server_ip), 3600);
        let disc_len = stack.on_link_change(true, 1_000, &mut out_buf).unwrap();
        let parsed_disc = parse_eth_ipv4_udp(&out_buf[..disc_len]).unwrap();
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
            panic!("expected DHCPREQUEST");
        };
        let parsed_req = parse_eth_ipv4_udp(&req_frame[..req_len]).unwrap();
        let ack_info =
            handle_dhcpv4_request(&server_cfg, parsed_req.payload, &mut dhcp_reply).unwrap();
        let ack_len = build_eth_ipv4_udp(
            &srv_params,
            &dhcp_reply[..ack_info.reply_len],
            &mut server_frame,
        )
        .unwrap();
        let _ = stack.handle_ethernet_frame(&server_frame[..ack_len], 1_030, 0, &mut out_buf);
        for _ in 0..8 {
            if stack.poll_tx(1_050, &mut out_buf).unwrap().is_none() {
                break;
            }
        }

        // Update health beacon and emit Ethernet frame via LanServiceStack::poll_tx.
        assert_eq!(stack.update_health_beacon(2_000), Ok(LAN_HEALTH_BEACON_LEN));

        let mut rx =
            UdpBroadcastBeaconRx::new(beacon_port).with_magic_prefix(LAN_HEALTH_BEACON_MAGIC);
        let mut table: LanHealthPeerTable<4> = LanHealthPeerTable::new();
        let mut ingested = false;
        for _ in 0..8 {
            let Some(frame_len) = stack.poll_tx(2_000, &mut out_buf).unwrap() else {
                break;
            };
            match table.ingest_ethernet_frame(&mut rx, &out_buf[..frame_len], 2_005) {
                Ok(LanHealthPeerUpdate::Inserted(0)) => {
                    ingested = true;
                    break;
                }
                Err(Status::NOT_FOUND) => continue,
                other => panic!("unexpected ingest outcome: {other:?}"),
            }
        }
        assert!(ingested);
        let peer = table.get_by_mac(dev_mac, 2_010).unwrap();
        assert_eq!(peer.ip, offered_ip);
        assert_eq!(peer.verdict, LanHealthVerdict::Ready);
        assert!(peer.link_up);
        assert_eq!(peer.captured_ms, 2_000);
        assert_eq!(peer.beacons_received, 1);

        // Non-beacon / wrong-port Ethernet frame returns NOT_FOUND without bumping malformed_beacons.
        let wrong_port_len = build_udp_beacon_frame(
            MAC_B,
            IP_B,
            9_999,
            9_999,
            BeaconTarget::LimitedBroadcast,
            1,
            1,
            b"NLH1payload",
            &mut out_buf,
        )
        .unwrap();
        assert_eq!(
            table.ingest_ethernet_frame(&mut rx, &out_buf[..wrong_port_len], 2_020),
            Err(Status::NOT_FOUND)
        );
        assert_eq!(table.stats().malformed_beacons, 0);

        // Valid NLH1 prefix but corrupted CRC increments malformed_beacons.
        let snap = stack.health_snapshot(2_050);
        let mut bad_payload = [0u8; LAN_HEALTH_BEACON_LEN];
        encode_lan_health_beacon(&snap, &mut bad_payload).unwrap();
        bad_payload[60] ^= 0xFF;
        let bad_frame_len = build_udp_beacon_frame(
            MAC_B,
            IP_B,
            beacon_port,
            beacon_port,
            BeaconTarget::LimitedBroadcast,
            1,
            2,
            &bad_payload,
            &mut out_buf,
        )
        .unwrap();
        assert_eq!(
            table.ingest_ethernet_frame(&mut rx, &out_buf[..bad_frame_len], 2_060),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(table.stats().malformed_beacons, 1);

        // Truncated payload directly to ingest_payload increments malformed_beacons.
        assert_eq!(
            table.ingest_payload(MAC_B, IP_B, b"NLH1short", 2_070),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(table.stats().malformed_beacons, 2);
        assert_eq!(table.active_count(2_070), 1);
    }

    #[test]
    fn peers_json_writer_empty_multi_peer_bounds_and_no_min_key() {
        let mut table: LanHealthPeerTable<5> = LanHealthPeerTable::new()
            .with_stale_timeout_ms(5_000)
            .with_expire_timeout_ms(15_000);
        let mut buf =
            [0u8; LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + 5 * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN];

        // 1. Empty table exact output.
        let empty_len = write_lan_health_peers_json(&table, 1_000, &mut buf).unwrap();
        assert!(empty_len <= LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN);
        let empty_json = core::str::from_utf8(&buf[..empty_len]).unwrap();
        assert_eq!(
            empty_json,
            concat!(
                "{\"now_ms\":1000,",
                "\"summary\":{\"total\":0,\"ready\":0,\"degraded\":0,\"faulted\":0,",
                "\"stale\":0,\"ptp_locked\":0,\"acd_conflicts\":0,\"acl_denied\":0,",
                "\"malformed\":0,\"max_abs_ptp_offset_us\":0},",
                "\"peers\":[]}"
            )
        );
        assert!(!empty_json.contains("\"min\""));
        assert!(!empty_json.contains("\"min_"));

        // 2. Multi-peer table with expired, stale, ready, degraded (i64::MIN ns), and faulted.
        // All ingests occur before MAC_A expires at t=16_000 so slot 0 remains resident and is
        // skipped by write_lan_health_peers_json at now_ms = 16_500.
        let b_exp = ready_beacon(IP_A, 1_000, Some(1_000));
        table.ingest_beacon(MAC_A, IP_A, &b_exp, 1_000).unwrap();

        // Slot 1: stale at now_ms = 16_500 (age = 6_500 >= 5_000).
        let b_stale = ready_beacon(IP_B, 10_000, Some(12_000));
        table.ingest_beacon(MAC_B, IP_B, &b_stale, 10_000).unwrap();

        // Slot 2: fresh Ready with negative PTP offset (-42_500 ns -> -42 us).
        let b_ready = ready_beacon(IP_C, 14_000, Some(-42_500));
        table.ingest_beacon(MAC_C, IP_C, &b_ready, 14_000).unwrap();

        // Slot 3: fresh Degraded with i64::MIN ns offset and worst-case counters.
        let mut b_deg = LanHealthBeacon::zero();
        b_deg.captured_ms = u64::MAX;
        b_deg.verdict = LanHealthVerdict::Degraded;
        b_deg.active_subsystems = u16::MAX;
        b_deg.link_up = false;
        b_deg.shutting_down = false;
        b_deg.active_ip = Some(Ipv4Addr::new(255, 255, 255, 255));
        b_deg.auto_ip_mode = AutoIpMode::LinkLocalProbing;
        b_deg.acd_conflicted = false;
        b_deg.ptp_locked = false;
        b_deg.ptp_offset_ns = Some(i64::MIN);
        b_deg.ptp_mean_path_delay_ns = Some(i64::MIN);
        b_deg.ptp_clock_updates = u32::MAX;
        b_deg.acd_conflicts = u16::MAX;
        b_deg.acd_retreats = u16::MAX;
        b_deg.acl_denied = u16::MAX;
        b_deg.malformed_frames = u16::MAX;
        table.ingest_beacon(MAC_D, IP_D, &b_deg, 15_000).unwrap();

        // Slot 4: fresh Faulted with None PTP fields.
        let mut b_flt = LanHealthBeacon::zero();
        b_flt.captured_ms = 15_500;
        b_flt.verdict = LanHealthVerdict::Faulted;
        b_flt.shutting_down = true;
        table.ingest_beacon(MAC_E, IP_E, &b_flt, 15_500).unwrap();

        assert!(table.entry_at(0).is_some());
        let now_ms = 16_500u32;
        let len = write_lan_health_peers_json(&table, now_ms, &mut buf).unwrap();
        assert!(
            len <= LAN_HEALTH_PEERS_JSON_HEADER_MAX_LEN + 4 * LAN_HEALTH_PEER_JSON_ENTRY_MAX_LEN
        );
        let json = core::str::from_utf8(&buf[..len]).unwrap();

        // Expired peer A must not appear.
        assert!(!json.contains("02:aa:bb:cc:dd:01"));
        // Stale peer B, ready peer C, degraded peer D, faulted peer E all appear.
        assert!(json.contains("\"total\":4"));
        assert!(json.contains("\"ready\":1"));
        assert!(json.contains("\"degraded\":1"));
        assert!(json.contains("\"faulted\":1"));
        assert!(json.contains("\"stale\":1"));
        assert!(json.contains("\"ptp_locked\":2"));
        assert!(json.contains("\"max_abs_ptp_offset_us\":9223372036854775"));
        assert!(json.contains(
            "\"mac\":\"02:aa:bb:cc:dd:02\",\"ip\":\"192.168.50.20\",\"verdict\":\"ready\",\"stale\":true"
        ));
        assert!(json.contains(
            "\"mac\":\"02:aa:bb:cc:dd:03\",\"ip\":\"192.168.50.30\",\"verdict\":\"ready\",\"stale\":false"
        ));
        assert!(json.contains("\"ptp_offset_us\":-42"));
        assert!(json.contains(
            "\"mac\":\"02:aa:bb:cc:dd:04\",\"ip\":\"255.255.255.255\",\"verdict\":\"degraded\",\"stale\":false"
        ));
        assert!(json.contains("\"ptp_offset_us\":-9223372036854775"));
        assert!(json.contains("\"ptp_mean_path_delay_us\":-9223372036854775"));
        assert!(json.contains("\"captured_ms\":18446744073709551615"));
        assert!(json.contains(
            "\"mac\":\"02:aa:bb:cc:dd:05\",\"ip\":\"192.168.50.50\",\"verdict\":\"faulted\",\"stale\":false"
        ));
        assert!(json.contains("\"ptp_offset_us\":null,\"ptp_mean_path_delay_us\":null"));
        assert!(!json.contains("\"min\""));
        assert!(!json.contains("\"min_"));

        // 3. Buffer-too-small at 0 and len - 1; exact fit at len succeeds.
        assert_eq!(
            write_lan_health_peers_json(&table, now_ms, &mut buf[..0]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            write_lan_health_peers_json(&table, now_ms, &mut buf[..len - 1]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(
            write_lan_health_peers_json(&table, now_ms, &mut buf[..len]),
            Ok(len)
        );
    }
}
