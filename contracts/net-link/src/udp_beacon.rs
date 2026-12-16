//! Zero-allocation `#![no_std]` periodic UDP broadcast and multicast beacon emitter and receiver.
//!
//! Encodes and parses compact binary health or discovery beacons in raw Ethernet II + IPv4 + UDP
//! frames with wrap-safe, jitter-free 32-bit millisecond scheduling and RFC 1112 multicast MAC
//! mapping. Uses no heap allocation, floating-point math, 64-bit division, or `unsafe` code.

use crate::frame::{
    ETHERNET_HEADER_LEN, UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::{Ipv4Addr, MacAddr};
use lemnos_core::{Result, Status};

/// Default inline payload capacity in bytes for [`UdpBroadcastBeacon`].
pub const DEFAULT_BEACON_MAX_PAYLOAD: usize = 128;

/// Default beacon transmit interval in milliseconds (`1_000` ms, 1 Hz).
pub const DEFAULT_BEACON_INTERVAL_MS: u32 = 1_000;

/// Default IPv4 Time-To-Live hop limit for link-local broadcast and multicast beacons (`1`).
pub const DEFAULT_BEACON_TTL: u8 = 1;

/// IEEE 802 / RFC 1112 Ethernet MAC prefix for IPv4 multicast frames (`01:00:5e`).
pub const IPV4_MULTICAST_MAC_PREFIX: [u8; 3] = [0x01, 0x00, 0x5E];

/// Half-range threshold for wrap-safe 32-bit modular time comparisons (`2^31`).
const WRAP_HALF_MS: u32 = 0x8000_0000;

/// Returns `true` when `ip` lies in the IPv4 multicast block (`224.0.0.0/4`).
pub const fn is_ipv4_multicast(ip: Ipv4Addr) -> bool {
    (ip.octets()[0] & 0xF0) == 0xE0
}

/// Maps an IPv4 multicast address (`224.0.0.0/4`) to its RFC 1112 Ethernet multicast MAC.
///
/// Maps `224..=239.a.b.c` to `01:00:5e:(a & 0x7F):b:c`. Returns `None` when `ip` is not a
/// multicast address.
pub const fn ipv4_multicast_mac(ip: Ipv4Addr) -> Option<MacAddr> {
    if !is_ipv4_multicast(ip) {
        return None;
    }
    let b = ip.octets();
    Some(MacAddr::new([
        IPV4_MULTICAST_MAC_PREFIX[0],
        IPV4_MULTICAST_MAC_PREFIX[1],
        IPV4_MULTICAST_MAC_PREFIX[2],
        b[1] & 0x7F,
        b[2],
        b[3],
    ]))
}

/// Computes the directed subnet broadcast IPv4 address (`ip | !netmask`).
///
/// For example, `192.168.1.10` with mask `255.255.255.0` produces `192.168.1.255`.
pub const fn subnet_broadcast_ipv4(ip: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    let a = ip.octets();
    let m = netmask.octets();
    Ipv4Addr::new(a[0] | !m[0], a[1] | !m[1], a[2] | !m[2], a[3] | !m[3])
}

/// Destination L2/L3 addressing mode for a UDP beacon frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BeaconTarget {
    /// Limited L2/L3 broadcast (`ff:ff:ff:ff:ff:ff`, `255.255.255.255`).
    LimitedBroadcast,
    /// Subnet-directed broadcast (`ff:ff:ff:ff:ff:ff`, `broadcast_ip`).
    SubnetBroadcast {
        /// Directed broadcast IPv4 address for the local subnet.
        broadcast_ip: Ipv4Addr,
    },
    /// IPv4 multicast (`01:00:5e:xx:xx:xx` per RFC 1112, `group_ip`).
    Multicast {
        /// IPv4 multicast group address in `224.0.0.0/4`.
        group_ip: Ipv4Addr,
    },
    /// Explicit L2 and L3 unicast destination.
    Unicast {
        /// Destination Ethernet MAC address.
        dst_mac: MacAddr,
        /// Destination IPv4 address.
        dst_ip: Ipv4Addr,
    },
}

impl BeaconTarget {
    /// Resolves this target to its destination `(dst_mac, dst_ip)` pair.
    ///
    /// Returns `None` for [`BeaconTarget::Multicast`] with a non-multicast address, or for
    /// [`BeaconTarget::SubnetBroadcast`] or [`BeaconTarget::Unicast`] with `0.0.0.0`.
    pub const fn resolve(&self) -> Option<(MacAddr, Ipv4Addr)> {
        match *self {
            Self::LimitedBroadcast => Some((MacAddr::BROADCAST, Ipv4Addr::BROADCAST)),
            Self::SubnetBroadcast { broadcast_ip } => {
                if broadcast_ip.is_unspecified() {
                    None
                } else {
                    Some((MacAddr::BROADCAST, broadcast_ip))
                }
            }
            Self::Multicast { group_ip } => match ipv4_multicast_mac(group_ip) {
                Some(mac) => Some((mac, group_ip)),
                None => None,
            },
            Self::Unicast { dst_mac, dst_ip } => {
                if dst_ip.is_unspecified() {
                    None
                } else {
                    Some((dst_mac, dst_ip))
                }
            }
        }
    }
}

/// Saturating transmit statistics for [`UdpBroadcastBeacon`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BeaconTxStats {
    /// Total beacon frames successfully encoded.
    pub frames_sent: u32,
    /// Cumulative Ethernet wire bytes across all successfully encoded frames.
    pub bytes_sent: u32,
    /// Cumulative UDP payload bytes across all successfully encoded frames.
    pub payload_bytes_sent: u32,
    /// Transmit attempts skipped because the beacon was not ready
    /// (missing payload, unspecified source IP, zero destination port, or invalid target).
    pub skipped_not_ready: u32,
    /// Transmit attempts that failed because the output buffer was too small.
    pub buffer_too_small: u32,
    /// Monotonic millisecond timestamp of the most recently encoded frame.
    pub last_sent_ms: u32,
    /// UDP payload length in bytes of the most recently encoded frame.
    pub last_payload_len: u16,
}

impl BeaconTxStats {
    /// Returns zeroed transmit statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            frames_sent: 0,
            bytes_sent: 0,
            payload_bytes_sent: 0,
            skipped_not_ready: 0,
            buffer_too_small: 0,
            last_sent_ms: 0,
            last_payload_len: 0,
        }
    }
}

/// Encodes one raw Ethernet II + IPv4 + UDP beacon frame directly into `out`.
///
/// Rejects unspecified `src_ip`, zero `dst_port`, empty `payload`, or an unresolvable `target`
/// with `Err(Status::INVALID_ARGUMENT)`. Clamps `ttl == 0` to [`DEFAULT_BEACON_TTL`] (`1`).
/// Returns `Ok(ETH_IPV4_UDP_HEADER_LEN + payload.len())` on success, or
/// `Err(Status::BUFFER_TOO_SMALL)` when `out` cannot hold the complete frame.
#[allow(clippy::too_many_arguments)]
pub fn build_udp_beacon_frame(
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    target: BeaconTarget,
    ttl: u8,
    ip_id: u16,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize> {
    if src_ip.is_unspecified() || dst_port == 0 || payload.is_empty() {
        return Err(Status::INVALID_ARGUMENT);
    }
    let Some((dst_mac, dst_ip)) = target.resolve() else {
        return Err(Status::INVALID_ARGUMENT);
    };

    let mut params = UdpFrameParams::new(src_mac, dst_mac, src_ip, dst_ip, src_port, dst_port);
    params.ttl = if ttl == 0 { DEFAULT_BEACON_TTL } else { ttl };
    params.identification = ip_id;
    build_eth_ipv4_udp(&params, payload, out)
}

/// Periodic zero-allocation UDP broadcast, multicast, or unicast beacon emitter.
///
/// Stores the latest compact binary health or discovery payload inline in `[u8; MAX_PAYLOAD]` and
/// emits Ethernet II + IPv4 + UDP frames on a wrap-safe, jitter-free 32-bit millisecond schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpBroadcastBeacon<const MAX_PAYLOAD: usize = DEFAULT_BEACON_MAX_PAYLOAD> {
    payload: [u8; MAX_PAYLOAD],
    payload_len: usize,
    has_payload: bool,
    src_mac: MacAddr,
    src_ip: Ipv4Addr,
    src_port: u16,
    dst_port: u16,
    target: BeaconTarget,
    ttl: u8,
    interval_ms: u32,
    enabled: bool,
    started: bool,
    next_due_ms: u32,
    next_ip_id: u16,
    stats: BeaconTxStats,
}

impl<const MAX_PAYLOAD: usize> UdpBroadcastBeacon<MAX_PAYLOAD> {
    /// Creates a new periodic UDP beacon emitter.
    ///
    /// Clamps `interval_ms == 0` to `1` so the cadence cannot spin at zero milliseconds.
    /// Starts enabled with [`DEFAULT_BEACON_TTL`] (`1`) and no payload loaded.
    pub const fn new(
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        src_port: u16,
        dst_port: u16,
        target: BeaconTarget,
        interval_ms: u32,
    ) -> Self {
        let clamped_interval = if interval_ms == 0 { 1 } else { interval_ms };
        Self {
            payload: [0u8; MAX_PAYLOAD],
            payload_len: 0,
            has_payload: false,
            src_mac,
            src_ip,
            src_port,
            dst_port,
            target,
            ttl: DEFAULT_BEACON_TTL,
            interval_ms: clamped_interval,
            enabled: true,
            started: false,
            next_due_ms: 0,
            next_ip_id: 1,
            stats: BeaconTxStats::zero(),
        }
    }

    /// Creates a limited-broadcast beacon with `src_port == dst_port` and
    /// [`BeaconTarget::LimitedBroadcast`].
    pub const fn broadcast(
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        dst_port: u16,
        interval_ms: u32,
    ) -> Self {
        Self::new(
            src_mac,
            src_ip,
            dst_port,
            dst_port,
            BeaconTarget::LimitedBroadcast,
            interval_ms,
        )
    }

    /// Creates a multicast beacon with `src_port == dst_port` and [`BeaconTarget::Multicast`].
    pub const fn multicast(
        src_mac: MacAddr,
        src_ip: Ipv4Addr,
        group_ip: Ipv4Addr,
        dst_port: u16,
        interval_ms: u32,
    ) -> Self {
        Self::new(
            src_mac,
            src_ip,
            dst_port,
            dst_port,
            BeaconTarget::Multicast { group_ip },
            interval_ms,
        )
    }

    /// Sets the IPv4 TTL hop limit, clamping `0` to `1`.
    pub const fn with_ttl(mut self, ttl: u8) -> Self {
        self.ttl = if ttl == 0 { 1 } else { ttl };
        self
    }

    /// Sets whether periodic emission starts enabled.
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Returns the configured source MAC address.
    pub const fn src_mac(&self) -> MacAddr {
        self.src_mac
    }

    /// Returns the configured source IPv4 address.
    pub const fn src_ip(&self) -> Ipv4Addr {
        self.src_ip
    }

    /// Returns the configured UDP source port.
    pub const fn src_port(&self) -> u16 {
        self.src_port
    }

    /// Returns the configured UDP destination port.
    pub const fn dst_port(&self) -> u16 {
        self.dst_port
    }

    /// Returns the configured destination target.
    pub const fn target(&self) -> BeaconTarget {
        self.target
    }

    /// Returns the configured IPv4 TTL hop limit (`>= 1`).
    pub const fn ttl(&self) -> u8 {
        self.ttl
    }

    /// Returns the configured transmit interval in milliseconds (`>= 1`).
    pub const fn interval_ms(&self) -> u32 {
        self.interval_ms
    }

    /// Returns `true` when periodic emission is enabled.
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Returns `true` when a valid payload is currently stored.
    pub const fn has_payload(&self) -> bool {
        self.has_payload
    }

    /// Updates the source IPv4 address used for subsequent frames.
    pub fn set_source_ip(&mut self, src_ip: Ipv4Addr) {
        self.src_ip = src_ip;
    }

    /// Updates the destination target used for subsequent frames.
    pub fn set_target(&mut self, target: BeaconTarget) {
        self.target = target;
    }

    /// Updates the transmit interval in milliseconds, clamping `0` to `1`.
    pub fn set_interval_ms(&mut self, interval_ms: u32) {
        self.interval_ms = if interval_ms == 0 { 1 } else { interval_ms };
    }

    /// Enables or disables periodic beacon emission.
    ///
    /// Disabling clears the active schedule anchor so re-enabling transmits on the next poll.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.started = false;
        }
    }

    /// Copies `payload` into the inline beacon buffer.
    ///
    /// Rejects empty slices with `Err(Status::INVALID_ARGUMENT)` and slices longer than
    /// `MAX_PAYLOAD` with `Err(Status::BUFFER_TOO_SMALL)`, preserving any previously stored
    /// payload on error.
    pub fn set_payload(&mut self, payload: &[u8]) -> Result<()> {
        if payload.is_empty() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if payload.len() > MAX_PAYLOAD {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        self.payload[..payload.len()].copy_from_slice(payload);
        self.payload_len = payload.len();
        self.has_payload = true;
        Ok(())
    }

    /// Clears the stored payload so periodic transmission pauses until new data is loaded.
    pub fn clear_payload(&mut self) {
        self.payload_len = 0;
        self.has_payload = false;
    }

    /// Returns the currently stored beacon payload slice, or an empty slice if none is loaded.
    pub fn payload(&self) -> &[u8] {
        if self.has_payload {
            &self.payload[..self.payload_len]
        } else {
            &[]
        }
    }

    /// Forces the next [`Self::poll_tx`] call to transmit immediately and re-anchor the schedule.
    pub fn trigger_now(&mut self) {
        self.started = false;
    }

    /// Returns `true` when the beacon is enabled, has a payload, and is due at `now_ms`.
    ///
    /// Uses wrap-safe 32-bit modular time comparison. Before the first scheduled transmission,
    /// returns `true` so the initial beacon fires immediately.
    pub const fn is_due(&self, now_ms: u32) -> bool {
        if !self.enabled || !self.has_payload {
            return false;
        }
        if !self.started {
            return true;
        }
        now_ms.wrapping_sub(self.next_due_ms) < WRAP_HALF_MS
    }

    /// Returns the next scheduled transmit deadline in milliseconds when the beacon is enabled,
    /// has a payload, and has already anchored its cadence.
    pub const fn next_due_ms(&self) -> Option<u32> {
        if self.enabled && self.has_payload && self.started {
            Some(self.next_due_ms)
        } else {
            None
        }
    }

    /// Encodes a complete Ethernet II + IPv4 + UDP beacon frame into `out` immediately.
    ///
    /// Ignores the periodic cadence and enabled flag, failing closed when no payload is loaded,
    /// `src_ip` is unspecified, `dst_port` is zero, `target` does not resolve, or `out` is too
    /// small. Updates [`BeaconTxStats`] and increments the IPv4 identification field (skipping
    /// `0`) on success.
    pub fn build_frame_now(&mut self, now_ms: u32, out: &mut [u8]) -> Result<usize> {
        if !self.has_payload
            || self.payload_len == 0
            || self.src_ip.is_unspecified()
            || self.dst_port == 0
        {
            self.stats.skipped_not_ready = self.stats.skipped_not_ready.saturating_add(1);
            return Err(Status::INVALID_ARGUMENT);
        }
        let Some((dst_mac, dst_ip)) = self.target.resolve() else {
            self.stats.skipped_not_ready = self.stats.skipped_not_ready.saturating_add(1);
            return Err(Status::INVALID_ARGUMENT);
        };

        self.encode_resolved(dst_mac, dst_ip, now_ms, out)
    }

    /// Polls the periodic schedule at wrap-safe monotonic timestamp `now_ms`.
    ///
    /// Returns `Ok(None)` when disabled, missing a payload, or not yet due. When due but not
    /// ready (unspecified `src_ip`, zero `dst_port`, or unresolvable `target`), increments
    /// [`BeaconTxStats::skipped_not_ready`] and returns `Ok(None)` without advancing the schedule.
    /// Returns `Err(Status::BUFFER_TOO_SMALL)` without advancing the schedule when `out` cannot
    /// hold the encoded frame.
    ///
    /// On success, advances `next_due_ms` by `interval_ms` without cumulative drift, re-anchoring
    /// cleanly to `now_ms + interval_ms` if the caller stalled past a full period.
    pub fn poll_tx(&mut self, now_ms: u32, out: &mut [u8]) -> Result<Option<usize>> {
        if !self.enabled || !self.has_payload || !self.is_due(now_ms) {
            return Ok(None);
        }
        if self.payload_len == 0 || self.src_ip.is_unspecified() || self.dst_port == 0 {
            self.stats.skipped_not_ready = self.stats.skipped_not_ready.saturating_add(1);
            return Ok(None);
        }
        let Some((dst_mac, dst_ip)) = self.target.resolve() else {
            self.stats.skipped_not_ready = self.stats.skipped_not_ready.saturating_add(1);
            return Ok(None);
        };

        let written = self.encode_resolved(dst_mac, dst_ip, now_ms, out)?;
        if !self.started {
            self.started = true;
            self.next_due_ms = now_ms.wrapping_add(self.interval_ms);
        } else {
            let next = self.next_due_ms.wrapping_add(self.interval_ms);
            if now_ms.wrapping_sub(next) < WRAP_HALF_MS {
                self.next_due_ms = now_ms.wrapping_add(self.interval_ms);
            } else {
                self.next_due_ms = next;
            }
        }
        Ok(Some(written))
    }

    /// Updates the inline payload and polls transmission at `now_ms` in one call.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `payload` is empty and
    /// `Err(Status::BUFFER_TOO_SMALL)` when `payload.len() > MAX_PAYLOAD` or when `out` is too
    /// small to hold a due frame.
    pub fn emit_payload_if_due(
        &mut self,
        payload: &[u8],
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<Option<usize>> {
        self.set_payload(payload)?;
        self.poll_tx(now_ms, out)
    }

    /// Returns a copy of the cumulative transmit statistics.
    pub const fn stats(&self) -> BeaconTxStats {
        self.stats
    }

    /// Resets cumulative transmit statistics to zero without altering configuration or schedule.
    pub fn reset_stats(&mut self) {
        self.stats = BeaconTxStats::zero();
    }

    fn encode_resolved(
        &mut self,
        dst_mac: MacAddr,
        dst_ip: Ipv4Addr,
        now_ms: u32,
        out: &mut [u8],
    ) -> Result<usize> {
        let ip_id = self.next_ip_id;
        let mut params = UdpFrameParams::new(
            self.src_mac,
            dst_mac,
            self.src_ip,
            dst_ip,
            self.src_port,
            self.dst_port,
        );
        params.ttl = self.ttl;
        params.identification = ip_id;

        match build_eth_ipv4_udp(&params, &self.payload[..self.payload_len], out) {
            Ok(written) => {
                let next_id = ip_id.wrapping_add(1);
                self.next_ip_id = if next_id == 0 { 1 } else { next_id };
                self.stats.frames_sent = self.stats.frames_sent.saturating_add(1);
                self.stats.bytes_sent = self.stats.bytes_sent.saturating_add(written as u32);
                self.stats.payload_bytes_sent = self
                    .stats
                    .payload_bytes_sent
                    .saturating_add(self.payload_len as u32);
                self.stats.last_sent_ms = now_ms;
                self.stats.last_payload_len = self.payload_len as u16;
                Ok(written)
            }
            Err(Status::BUFFER_TOO_SMALL) => {
                self.stats.buffer_too_small = self.stats.buffer_too_small.saturating_add(1);
                Err(Status::BUFFER_TOO_SMALL)
            }
            Err(status) => {
                self.stats.skipped_not_ready = self.stats.skipped_not_ready.saturating_add(1);
                Err(status)
            }
        }
    }
}

/// Validated UDP beacon extracted from an Ethernet II + IPv4 + UDP frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReceivedBeacon<'a> {
    /// Source Ethernet MAC address.
    pub src_mac: MacAddr,
    /// Destination Ethernet MAC address.
    pub dst_mac: MacAddr,
    /// Source IPv4 address.
    pub src_ip: Ipv4Addr,
    /// Destination IPv4 address.
    pub dst_ip: Ipv4Addr,
    /// Source UDP port.
    pub src_port: u16,
    /// Destination UDP port.
    pub dst_port: u16,
    /// Byte offset of `payload` within the incoming Ethernet frame slice.
    pub payload_offset: usize,
    /// Borrowed UDP beacon payload slice.
    pub payload: &'a [u8],
}

fn beacon_dest_matches(
    dst_mac: MacAddr,
    dst_ip: Ipv4Addr,
    target_filter: Option<BeaconTarget>,
) -> bool {
    match target_filter {
        Some(target) => target.resolve() == Some((dst_mac, dst_ip)),
        None => {
            let is_limited_broadcast =
                dst_mac == MacAddr::BROADCAST && dst_ip == Ipv4Addr::BROADCAST;
            let is_subnet_broadcast = dst_mac == MacAddr::BROADCAST
                && !dst_ip.is_unspecified()
                && !is_ipv4_multicast(dst_ip);
            let is_multicast = ipv4_multicast_mac(dst_ip) == Some(dst_mac);
            is_limited_broadcast || is_subnet_broadcast || is_multicast
        }
    }
}

/// Parses and validates an untrusted Ethernet II + IPv4 + UDP beacon frame.
///
/// Rejects non-IPv4/UDP frames, IPv4 fragments, invalid checksums, and empty payloads. Requires
/// `expected_dst_port == 0` or a matching UDP destination port. When `target_filter` is `None`,
/// accepts limited broadcast, subnet broadcast, or RFC 1112 IPv4 multicast destinations; when
/// `Some(target)`, requires an exact match against [`BeaconTarget::resolve`]. When `magic_prefix`
/// is `Some(magic)`, requires `payload` to start with those four bytes.
pub fn parse_udp_beacon_frame<'a>(
    frame: &'a [u8],
    expected_dst_port: u16,
    target_filter: Option<BeaconTarget>,
    magic_prefix: Option<[u8; 4]>,
) -> Option<ReceivedBeacon<'a>> {
    let parsed = parse_eth_ipv4_udp(frame).ok()?;
    if (parsed.ipv4.flags_frag_offset & 0x3FFF) != 0 || parsed.payload.is_empty() {
        return None;
    }
    if expected_dst_port != 0 && parsed.udp.dst_port != expected_dst_port {
        return None;
    }
    if !beacon_dest_matches(parsed.eth.dst_mac, parsed.ipv4.dst_ip, target_filter) {
        return None;
    }
    if let Some(magic) = magic_prefix
        && (parsed.payload.len() < 4 || parsed.payload[..4] != magic)
    {
        return None;
    }
    let payload_offset = ETHERNET_HEADER_LEN + parsed.ipv4.header_len + UDP_HEADER_LEN;
    Some(ReceivedBeacon {
        src_mac: parsed.eth.src_mac,
        dst_mac: parsed.eth.dst_mac,
        src_ip: parsed.ipv4.src_ip,
        dst_ip: parsed.ipv4.dst_ip,
        src_port: parsed.udp.src_port,
        dst_port: parsed.udp.dst_port,
        payload_offset,
        payload: parsed.payload,
    })
}

/// Saturating receive statistics for [`UdpBroadcastBeaconRx`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BeaconRxStats {
    /// Total beacon frames accepted.
    pub frames_accepted: u32,
    /// Cumulative UDP payload bytes across all accepted beacon frames.
    pub bytes_received: u32,
    /// Valid UDP frames rejected because destination port or L2/L3 target did not match.
    pub rejected_port_or_dest: u32,
    /// Matching-destination beacons rejected because the 4-byte magic prefix did not match.
    pub rejected_magic: u32,
    /// Truncated, malformed, bad-checksum, fragmented, or empty-payload frames rejected.
    pub rejected_malformed: u32,
    /// Monotonic millisecond timestamp of the most recently accepted beacon frame.
    pub last_rx_ms: u32,
    /// UDP payload length in bytes of the most recently accepted beacon frame.
    pub last_payload_len: u16,
    /// Source IPv4 address of the most recently accepted beacon frame.
    pub last_src_ip: Ipv4Addr,
}

impl BeaconRxStats {
    /// Returns zeroed receive statistics usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            frames_accepted: 0,
            bytes_received: 0,
            rejected_port_or_dest: 0,
            rejected_magic: 0,
            rejected_malformed: 0,
            last_rx_ms: 0,
            last_payload_len: 0,
            last_src_ip: Ipv4Addr::UNSPECIFIED,
        }
    }
}

/// Zero-allocation receiver and fail-closed filter for incoming UDP beacon frames.
///
/// Validates Ethernet II + IPv4 + UDP headers and checksums, rejects IPv4 fragments and empty
/// payloads, checks the configured UDP destination port, L2/L3 [`BeaconTarget`] filter, and
/// optional 4-byte payload magic prefix, and tracks saturating [`BeaconRxStats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpBroadcastBeaconRx {
    dst_port: u16,
    target_filter: Option<BeaconTarget>,
    magic_prefix: Option<[u8; 4]>,
    stats: BeaconRxStats,
}

impl UdpBroadcastBeaconRx {
    /// Creates a new beacon receiver listening on `dst_port` (`0` matches any UDP destination
    /// port) with default broadcast/multicast destination filtering and no magic prefix.
    pub const fn new(dst_port: u16) -> Self {
        Self {
            dst_port,
            target_filter: None,
            magic_prefix: None,
            stats: BeaconRxStats::zero(),
        }
    }

    /// Restricts acceptance to frames matching `target` via [`BeaconTarget::resolve`].
    pub const fn with_target_filter(mut self, target: BeaconTarget) -> Self {
        self.target_filter = Some(target);
        self
    }

    /// Requires accepted beacon payloads to begin with the 4-byte `magic` prefix.
    pub const fn with_magic_prefix(mut self, magic: [u8; 4]) -> Self {
        self.magic_prefix = Some(magic);
        self
    }

    /// Returns the configured UDP destination port (`0` accepts any port).
    pub const fn dst_port(&self) -> u16 {
        self.dst_port
    }

    /// Returns the optional explicit destination [`BeaconTarget`] filter.
    pub const fn target_filter(&self) -> Option<BeaconTarget> {
        self.target_filter
    }

    /// Returns the optional 4-byte payload magic prefix filter.
    pub const fn magic_prefix(&self) -> Option<[u8; 4]> {
        self.magic_prefix
    }

    /// Returns a copy of cumulative receive statistics.
    pub const fn stats(&self) -> BeaconRxStats {
        self.stats
    }

    /// Replaces or clears the optional destination [`BeaconTarget`] filter.
    pub fn set_target_filter(&mut self, target: Option<BeaconTarget>) {
        self.target_filter = target;
    }

    /// Replaces or clears the optional 4-byte payload magic prefix filter.
    pub fn set_magic_prefix(&mut self, magic: Option<[u8; 4]>) {
        self.magic_prefix = magic;
    }

    /// Resets cumulative receive statistics to zero without altering filter settings.
    pub fn reset_stats(&mut self) {
        self.stats = BeaconRxStats::zero();
    }

    /// Parses, validates, and filters one untrusted Ethernet II frame at monotonic timestamp
    /// `now_ms`.
    ///
    /// Non-IPv4 frames (such as ARP) and valid IPv4 frames carrying non-UDP protocols (such as
    /// ICMPv4 or TCP) return `None` without incrementing rejection counters. Truncated frames,
    /// malformed IPv4/UDP headers, bad checksums, IPv4 fragments, and empty UDP payloads increment
    /// [`BeaconRxStats::rejected_malformed`]. Valid UDP frames with a non-matching port or L2/L3
    /// destination increment [`BeaconRxStats::rejected_port_or_dest`]. Frames failing the 4-byte
    /// magic prefix check increment [`BeaconRxStats::rejected_magic`].
    pub fn ingest_ethernet_frame<'a>(
        &mut self,
        frame: &'a [u8],
        now_ms: u32,
    ) -> Option<ReceivedBeacon<'a>> {
        let parsed = match parse_eth_ipv4_udp(frame) {
            Ok(parsed) => parsed,
            Err(Status::NOT_SUPPORTED) => return None,
            Err(_) => {
                self.stats.rejected_malformed = self.stats.rejected_malformed.saturating_add(1);
                return None;
            }
        };

        if (parsed.ipv4.flags_frag_offset & 0x3FFF) != 0 || parsed.payload.is_empty() {
            self.stats.rejected_malformed = self.stats.rejected_malformed.saturating_add(1);
            return None;
        }

        if (self.dst_port != 0 && parsed.udp.dst_port != self.dst_port)
            || !beacon_dest_matches(parsed.eth.dst_mac, parsed.ipv4.dst_ip, self.target_filter)
        {
            self.stats.rejected_port_or_dest = self.stats.rejected_port_or_dest.saturating_add(1);
            return None;
        }

        if let Some(magic) = self.magic_prefix
            && (parsed.payload.len() < 4 || parsed.payload[..4] != magic)
        {
            self.stats.rejected_magic = self.stats.rejected_magic.saturating_add(1);
            return None;
        }

        let payload_offset = ETHERNET_HEADER_LEN + parsed.ipv4.header_len + UDP_HEADER_LEN;
        self.stats.frames_accepted = self.stats.frames_accepted.saturating_add(1);
        self.stats.bytes_received = self
            .stats
            .bytes_received
            .saturating_add(parsed.payload.len() as u32);
        self.stats.last_rx_ms = now_ms;
        self.stats.last_payload_len = parsed.payload.len() as u16;
        self.stats.last_src_ip = parsed.ipv4.src_ip;

        Some(ReceivedBeacon {
            src_mac: parsed.eth.src_mac,
            dst_mac: parsed.eth.dst_mac,
            src_ip: parsed.ipv4.src_ip,
            dst_ip: parsed.ipv4.dst_ip,
            src_port: parsed.udp.src_port,
            dst_port: parsed.udp.dst_port,
            payload_offset,
            payload: parsed.payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{
        ETH_IPV4_UDP_HEADER_LEN, ETHERTYPE_IPV4, IP_PROTO_UDP, IPV4_DEFAULT_TTL,
        IPV4_MIN_HEADER_LEN, build_eth_arp_frame, build_eth_ipv4_packet,
    };
    use crate::icmp::{IP_PROTO_ICMPV4, internet_checksum};
    use crate::link_local::{ArpOpcode, ArpPacket};

    const SRC_MAC: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    const DST_MAC: MacAddr = MacAddr::new([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    const SRC_IP: Ipv4Addr = Ipv4Addr::new(192, 168, 10, 42);
    const MCAST_IP: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 99);

    #[test]
    fn constants_and_const_constructors() {
        let max_payload = DEFAULT_BEACON_MAX_PAYLOAD;
        let default_interval = DEFAULT_BEACON_INTERVAL_MS;
        let default_ttl = DEFAULT_BEACON_TTL;
        let mcast_prefix = IPV4_MULTICAST_MAC_PREFIX;

        assert_eq!(max_payload, 128);
        assert_eq!(default_interval, 1_000);
        assert_eq!(default_ttl, 1);
        assert_eq!(mcast_prefix, [0x01, 0x00, 0x5E]);

        const CONST_IS_MCAST: bool = is_ipv4_multicast(MCAST_IP);
        const CONST_MCAST_MAC: Option<MacAddr> = ipv4_multicast_mac(MCAST_IP);
        const CONST_SUBNET_BCAST: Ipv4Addr = subnet_broadcast_ipv4(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 0),
        );
        const CONST_RESOLVED: Option<(MacAddr, Ipv4Addr)> =
            BeaconTarget::LimitedBroadcast.resolve();
        const CONST_STATS: BeaconTxStats = BeaconTxStats::zero();
        const CONST_BEACON: UdpBroadcastBeacon =
            UdpBroadcastBeacon::broadcast(SRC_MAC, SRC_IP, 5_800, 0)
                .with_ttl(0)
                .with_enabled(false);
        const CONST_MCAST_BEACON: UdpBroadcastBeacon<64> =
            UdpBroadcastBeacon::multicast(SRC_MAC, SRC_IP, MCAST_IP, 5_801, 500).with_ttl(4);

        let is_mcast = CONST_IS_MCAST;
        let mcast_mac = CONST_MCAST_MAC;
        let subnet_bcast = CONST_SUBNET_BCAST;
        let resolved = CONST_RESOLVED;
        let stats = CONST_STATS;
        let beacon = CONST_BEACON;
        let mcast_beacon = CONST_MCAST_BEACON;

        assert!(is_mcast);
        assert_eq!(
            mcast_mac,
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x7F, 0x2A, 0x63]))
        );
        assert_eq!(subnet_bcast, Ipv4Addr::new(192, 168, 1, 255));
        assert_eq!(resolved, Some((MacAddr::BROADCAST, Ipv4Addr::BROADCAST)));
        assert_eq!(stats, BeaconTxStats::default());
        assert_eq!(beacon.interval_ms(), 1);
        assert_eq!(beacon.ttl(), 1);
        assert!(!beacon.is_enabled());
        assert!(!beacon.has_payload());
        assert!(!beacon.is_due(0));
        assert_eq!(beacon.next_due_ms(), None);

        assert_eq!(mcast_beacon.src_mac(), SRC_MAC);
        assert_eq!(mcast_beacon.src_ip(), SRC_IP);
        assert_eq!(mcast_beacon.src_port(), 5_801);
        assert_eq!(mcast_beacon.dst_port(), 5_801);
        assert_eq!(mcast_beacon.ttl(), 4);
        assert_eq!(mcast_beacon.interval_ms(), 500);
        assert!(mcast_beacon.is_enabled());
    }

    #[test]
    fn multicast_mac_and_subnet_broadcast_helpers() {
        assert!(!is_ipv4_multicast(Ipv4Addr::UNSPECIFIED));
        assert!(!is_ipv4_multicast(Ipv4Addr::new(223, 255, 255, 255)));
        assert!(is_ipv4_multicast(Ipv4Addr::new(224, 0, 0, 0)));
        assert!(is_ipv4_multicast(Ipv4Addr::new(239, 255, 255, 255)));
        assert!(!is_ipv4_multicast(Ipv4Addr::new(240, 0, 0, 0)));
        assert!(!is_ipv4_multicast(Ipv4Addr::BROADCAST));

        // RFC 1112 bit-23 masking: 239.255.42.99 -> 01:00:5e:7f:2a:63
        assert_eq!(
            ipv4_multicast_mac(Ipv4Addr::new(239, 255, 42, 99)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x7F, 0x2A, 0x63]))
        );
        // Bit 7 of second octet cleared (0x80 & 0x7F == 0x00)
        assert_eq!(
            ipv4_multicast_mac(Ipv4Addr::new(224, 128, 1, 2)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x01, 0x02]))
        );
        assert_eq!(
            ipv4_multicast_mac(Ipv4Addr::new(224, 0, 0, 251)),
            Some(MacAddr::new([0x01, 0x00, 0x5E, 0x00, 0x00, 0xFB]))
        );
        assert_eq!(ipv4_multicast_mac(Ipv4Addr::new(192, 168, 1, 1)), None);
        assert_eq!(ipv4_multicast_mac(Ipv4Addr::BROADCAST), None);

        assert_eq!(
            subnet_broadcast_ipv4(
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(255, 255, 255, 0)
            ),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert_eq!(
            subnet_broadcast_ipv4(
                Ipv4Addr::new(10, 42, 7, 1),
                Ipv4Addr::new(255, 255, 255, 252)
            ),
            Ipv4Addr::new(10, 42, 7, 3)
        );
        assert_eq!(
            subnet_broadcast_ipv4(Ipv4Addr::new(172, 16, 5, 9), Ipv4Addr::new(255, 240, 0, 0)),
            Ipv4Addr::new(172, 31, 255, 255)
        );
    }

    #[test]
    fn target_modes_and_64_byte_health_payload_roundtrip() {
        let mut health_payload = [0u8; 64];
        let mut i = 0;
        while i < health_payload.len() {
            health_payload[i] = (i as u8).wrapping_mul(5).wrapping_add(1);
            i += 1;
        }

        let subnet_ip = subnet_broadcast_ipv4(SRC_IP, Ipv4Addr::new(255, 255, 255, 0));
        let unicast_ip = Ipv4Addr::new(192, 168, 10, 1);

        let cases = [
            (
                BeaconTarget::LimitedBroadcast,
                MacAddr::BROADCAST,
                Ipv4Addr::BROADCAST,
                DEFAULT_BEACON_TTL,
            ),
            (
                BeaconTarget::SubnetBroadcast {
                    broadcast_ip: subnet_ip,
                },
                MacAddr::BROADCAST,
                subnet_ip,
                2,
            ),
            (
                BeaconTarget::Multicast { group_ip: MCAST_IP },
                MacAddr::new([0x01, 0x00, 0x5E, 0x7F, 0x2A, 0x63]),
                MCAST_IP,
                4,
            ),
            (
                BeaconTarget::Unicast {
                    dst_mac: DST_MAC,
                    dst_ip: unicast_ip,
                },
                DST_MAC,
                unicast_ip,
                64,
            ),
        ];

        let mut frame = [0u8; 160];
        for (idx, (target, expected_mac, expected_ip, ttl)) in cases.into_iter().enumerate() {
            let mut beacon =
                UdpBroadcastBeacon::<64>::new(SRC_MAC, SRC_IP, 40_000, 5_800, target, 1_000)
                    .with_ttl(ttl);
            let len = beacon
                .emit_payload_if_due(&health_payload, 1_000 + idx as u32, &mut frame)
                .unwrap()
                .unwrap();
            assert_eq!(len, ETH_IPV4_UDP_HEADER_LEN + 64);

            let parsed = parse_eth_ipv4_udp(&frame[..len]).unwrap();
            assert_eq!(parsed.eth.src_mac, SRC_MAC);
            assert_eq!(parsed.eth.dst_mac, expected_mac);
            assert_eq!(parsed.eth.ethertype, ETHERTYPE_IPV4);
            assert_eq!(parsed.ipv4.src_ip, SRC_IP);
            assert_eq!(parsed.ipv4.dst_ip, expected_ip);
            assert_eq!(parsed.ipv4.protocol, IP_PROTO_UDP);
            assert_eq!(parsed.ipv4.ttl, ttl);
            assert_eq!(parsed.ipv4.identification, 1);
            assert_eq!(parsed.udp.src_port, 40_000);
            assert_eq!(parsed.udp.dst_port, 5_800);
            assert_ne!(parsed.udp.checksum, 0);
            assert_eq!(parsed.payload, &health_payload[..]);

            // Verify standalone helper produces the same wire frame.
            let mut direct = [0u8; 160];
            let direct_len = build_udp_beacon_frame(
                SRC_MAC,
                SRC_IP,
                40_000,
                5_800,
                target,
                ttl,
                1,
                &health_payload,
                &mut direct,
            )
            .unwrap();
            assert_eq!(direct_len, len);
            assert_eq!(&direct[..direct_len], &frame[..len]);
        }
    }

    #[test]
    fn jitter_free_cadence_stall_reanchor_and_u32_rollover() {
        let mut beacon = UdpBroadcastBeacon::<32>::broadcast(SRC_MAC, SRC_IP, 5_800, 1_000);
        beacon.set_payload(b"beacon-v1").unwrap();

        let mut frame = [0u8; 128];

        // First beacon fires immediately and anchors next_due_ms = 2_000.
        assert!(beacon.is_due(1_000));
        assert_eq!(beacon.next_due_ms(), None);
        assert!(beacon.poll_tx(1_000, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(2_000));
        assert!(!beacon.is_due(1_999));
        assert_eq!(beacon.poll_tx(1_999, &mut frame).unwrap(), None);

        // Late poll at +1005 ms still schedules +2000 ms (zero cumulative drift).
        assert!(beacon.poll_tx(2_005, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(3_000));

        // Late poll at +2003 ms still schedules +3000 ms (zero cumulative drift).
        assert!(beacon.poll_tx(3_003, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(4_000));

        // Stall past multiple periods re-anchors cleanly to now_ms + interval_ms.
        assert!(beacon.poll_tx(6_500, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(7_500));

        // Stall of exactly one full period (now_ms == next) also re-anchors cleanly.
        assert!(beacon.poll_tx(8_500, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(9_500));

        // Wrap-safe u32::MAX rollover.
        beacon.trigger_now();
        assert_eq!(beacon.next_due_ms(), None);
        let pre_wrap = u32::MAX - 400;
        let expected_due = pre_wrap.wrapping_add(1_000); // 599
        assert_eq!(expected_due, 599);

        assert!(beacon.poll_tx(pre_wrap, &mut frame).unwrap().is_some());
        assert_eq!(beacon.next_due_ms(), Some(expected_due));
        assert!(!beacon.is_due(u32::MAX));
        assert_eq!(beacon.poll_tx(u32::MAX, &mut frame).unwrap(), None);
        assert!(!beacon.is_due(expected_due - 1));
        assert_eq!(beacon.poll_tx(expected_due - 1, &mut frame).unwrap(), None);

        // Poll 5 ms late after rollover keeps exact rollover cadence.
        assert!(
            beacon
                .poll_tx(expected_due + 5, &mut frame)
                .unwrap()
                .is_some()
        );
        assert_eq!(beacon.next_due_ms(), Some(expected_due + 1_000));
    }

    #[test]
    fn fail_closed_checks_and_exact_stats() {
        let mut beacon = UdpBroadcastBeacon::<16>::broadcast(SRC_MAC, SRC_IP, 5_800, 1_000);
        let mut frame = [0u8; 128];

        // Empty and oversized payloads fail closed.
        assert_eq!(beacon.set_payload(&[]), Err(Status::INVALID_ARGUMENT));
        assert_eq!(
            beacon.set_payload(&[0xAA; 17]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert!(beacon.payload().is_empty());
        assert_eq!(beacon.poll_tx(100, &mut frame), Ok(None));

        // build_frame_now without payload increments skipped_not_ready.
        assert_eq!(
            beacon.build_frame_now(100, &mut frame),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(beacon.stats().skipped_not_ready, 1);

        // Standalone helper rejects empty payload, unspecified src_ip, zero dst_port, bad target.
        assert_eq!(
            build_udp_beacon_frame(
                SRC_MAC,
                SRC_IP,
                5_800,
                5_800,
                BeaconTarget::LimitedBroadcast,
                1,
                1,
                &[],
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_beacon_frame(
                SRC_MAC,
                Ipv4Addr::UNSPECIFIED,
                5_800,
                5_800,
                BeaconTarget::LimitedBroadcast,
                1,
                1,
                b"ok",
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_beacon_frame(
                SRC_MAC,
                SRC_IP,
                5_800,
                0,
                BeaconTarget::LimitedBroadcast,
                1,
                1,
                b"ok",
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            build_udp_beacon_frame(
                SRC_MAC,
                SRC_IP,
                5_800,
                5_800,
                BeaconTarget::Multicast {
                    group_ip: Ipv4Addr::new(192, 168, 1, 1),
                },
                1,
                1,
                b"ok",
                &mut frame,
            ),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            BeaconTarget::SubnetBroadcast {
                broadcast_ip: Ipv4Addr::UNSPECIFIED,
            }
            .resolve(),
            None
        );
        assert_eq!(
            BeaconTarget::Unicast {
                dst_mac: DST_MAC,
                dst_ip: Ipv4Addr::UNSPECIFIED,
            }
            .resolve(),
            None
        );

        // Load a valid payload; oversized update leaves existing payload intact.
        beacon.set_payload(b"health01").unwrap();
        assert_eq!(
            beacon.set_payload(&[0xBB; 17]),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(beacon.payload(), b"health01");

        // Unspecified source IP skips without advancing schedule.
        beacon.set_source_ip(Ipv4Addr::UNSPECIFIED);
        assert_eq!(beacon.poll_tx(200, &mut frame), Ok(None));
        assert_eq!(beacon.stats().skipped_not_ready, 2);
        assert_eq!(beacon.next_due_ms(), None);

        // Invalid multicast target also skips without advancing schedule.
        beacon.set_source_ip(SRC_IP);
        beacon.set_target(BeaconTarget::Multicast {
            group_ip: Ipv4Addr::new(10, 0, 0, 1),
        });
        assert_eq!(beacon.poll_tx(250, &mut frame), Ok(None));
        assert_eq!(beacon.stats().skipped_not_ready, 3);
        assert_eq!(beacon.next_due_ms(), None);

        // Restoring valid target makes beacon ready; too-small output buffer fails cleanly.
        beacon.set_target(BeaconTarget::LimitedBroadcast);
        let mut tiny = [0u8; ETH_IPV4_UDP_HEADER_LEN + 7];
        assert_eq!(
            beacon.poll_tx(300, &mut tiny),
            Err(Status::BUFFER_TOO_SMALL)
        );
        assert_eq!(beacon.stats().buffer_too_small, 1);
        assert_eq!(beacon.next_due_ms(), None);

        // Full buffer immediately succeeds with ip_id == 1.
        let written = beacon.poll_tx(300, &mut frame).unwrap().unwrap();
        assert_eq!(written, ETH_IPV4_UDP_HEADER_LEN + 8);
        assert_eq!(
            parse_eth_ipv4_udp(&frame[..written])
                .unwrap()
                .ipv4
                .identification,
            1
        );

        // Disable pauses transmission; re-enable emits immediately on next poll.
        beacon.set_enabled(false);
        assert!(!beacon.is_due(5_000));
        assert_eq!(beacon.next_due_ms(), None);
        assert_eq!(beacon.poll_tx(5_000, &mut frame), Ok(None));

        beacon.set_enabled(true);
        assert!(beacon.is_due(5_050));
        let written2 = beacon.poll_tx(5_050, &mut frame).unwrap().unwrap();
        assert_eq!(written2, ETH_IPV4_UDP_HEADER_LEN + 8);
        assert_eq!(
            parse_eth_ipv4_udp(&frame[..written2])
                .unwrap()
                .ipv4
                .identification,
            2
        );
        assert_eq!(beacon.next_due_ms(), Some(6_050));

        // trigger_now fires before next_due_ms.
        beacon.trigger_now();
        let written3 = beacon.poll_tx(5_100, &mut frame).unwrap().unwrap();
        assert_eq!(written3, ETH_IPV4_UDP_HEADER_LEN + 8);
        assert_eq!(beacon.next_due_ms(), Some(6_100));

        // clear_payload pauses emission.
        beacon.clear_payload();
        assert!(!beacon.has_payload());
        assert!(beacon.payload().is_empty());
        assert_eq!(beacon.poll_tx(9_000, &mut frame), Ok(None));

        // Verify exact stats counters.
        assert_eq!(
            beacon.stats(),
            BeaconTxStats {
                frames_sent: 3,
                bytes_sent: (ETH_IPV4_UDP_HEADER_LEN as u32 + 8) * 3,
                payload_bytes_sent: 24,
                skipped_not_ready: 3,
                buffer_too_small: 1,
                last_sent_ms: 5_100,
                last_payload_len: 8,
            }
        );

        beacon.reset_stats();
        assert_eq!(beacon.stats(), BeaconTxStats::zero());
    }

    #[test]
    fn ip_id_wraps_skipping_zero_and_interval_clamp() {
        let mut beacon = UdpBroadcastBeacon::<8>::broadcast(SRC_MAC, SRC_IP, 5_800, 1_000);
        beacon.set_interval_ms(0);
        assert_eq!(beacon.interval_ms(), 1);
        beacon.set_payload(b"id").unwrap();
        beacon.next_ip_id = u16::MAX;

        let mut frame = [0u8; 96];
        let len1 = beacon.build_frame_now(10, &mut frame).unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&frame[..len1])
                .unwrap()
                .ipv4
                .identification,
            u16::MAX
        );
        let len2 = beacon.build_frame_now(11, &mut frame).unwrap();
        assert_eq!(
            parse_eth_ipv4_udp(&frame[..len2])
                .unwrap()
                .ipv4
                .identification,
            1
        );

        // Standalone helper clamps ttl == 0 to DEFAULT_BEACON_TTL (1).
        let direct_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            0,
            5_800,
            BeaconTarget::LimitedBroadcast,
            0,
            42,
            b"id",
            &mut frame,
        )
        .unwrap();
        let parsed = parse_eth_ipv4_udp(&frame[..direct_len]).unwrap();
        assert_eq!(parsed.ipv4.ttl, DEFAULT_BEACON_TTL);
        assert_eq!(parsed.udp.src_port, 0);
        assert_eq!(parsed.ipv4.identification, 42);
    }

    #[test]
    fn rx_const_constructors_and_all_target_modes() {
        const MAGIC: [u8; 4] = *b"DHB1";
        const RX_STATS: BeaconRxStats = BeaconRxStats::zero();
        const RX_CONST: UdpBroadcastBeaconRx = UdpBroadcastBeaconRx::new(5_800)
            .with_target_filter(BeaconTarget::Multicast { group_ip: MCAST_IP })
            .with_magic_prefix(MAGIC);

        let rx_stats = RX_STATS;
        let rx_const = RX_CONST;
        assert_eq!(rx_stats, BeaconRxStats::default());
        assert_eq!(rx_const.dst_port(), 5_800);
        assert_eq!(
            rx_const.target_filter(),
            Some(BeaconTarget::Multicast { group_ip: MCAST_IP })
        );
        assert_eq!(rx_const.magic_prefix(), Some(MAGIC));
        assert_eq!(rx_const.stats(), BeaconRxStats::zero());

        let subnet_ip = subnet_broadcast_ipv4(SRC_IP, Ipv4Addr::new(255, 255, 255, 0));
        let unicast_ip = Ipv4Addr::new(192, 168, 10, 1);
        let payload = b"DHB1-node-health";

        let mut bcast_frame = [0u8; 128];
        let bcast_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            40_001,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            1,
            payload,
            &mut bcast_frame,
        )
        .unwrap();

        let mut subnet_frame = [0u8; 128];
        let subnet_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            40_002,
            5_800,
            BeaconTarget::SubnetBroadcast {
                broadcast_ip: subnet_ip,
            },
            1,
            2,
            payload,
            &mut subnet_frame,
        )
        .unwrap();

        let mut mcast_frame = [0u8; 128];
        let mcast_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            40_003,
            5_800,
            BeaconTarget::Multicast { group_ip: MCAST_IP },
            1,
            3,
            payload,
            &mut mcast_frame,
        )
        .unwrap();

        let mut unicast_frame = [0u8; 128];
        let unicast_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            40_004,
            5_800,
            BeaconTarget::Unicast {
                dst_mac: DST_MAC,
                dst_ip: unicast_ip,
            },
            1,
            4,
            payload,
            &mut unicast_frame,
        )
        .unwrap();

        // Default target_filter = None accepts limited broadcast, subnet broadcast, and RFC 1112
        // multicast, while rejecting unicast.
        let mut rx = UdpBroadcastBeaconRx::new(5_800).with_magic_prefix(MAGIC);

        let b1 = rx
            .ingest_ethernet_frame(&bcast_frame[..bcast_len], 100)
            .unwrap();
        assert_eq!(b1.src_mac, SRC_MAC);
        assert_eq!(b1.dst_mac, MacAddr::BROADCAST);
        assert_eq!(b1.src_ip, SRC_IP);
        assert_eq!(b1.dst_ip, Ipv4Addr::BROADCAST);
        assert_eq!(b1.src_port, 40_001);
        assert_eq!(b1.dst_port, 5_800);
        assert_eq!(b1.payload_offset, ETH_IPV4_UDP_HEADER_LEN);
        assert_eq!(b1.payload, payload);
        assert_eq!(
            &bcast_frame[b1.payload_offset..b1.payload_offset + b1.payload.len()],
            payload
        );
        assert_eq!(
            parse_udp_beacon_frame(&bcast_frame[..bcast_len], 5_800, None, Some(MAGIC)),
            Some(b1)
        );
        // Wildcard port 0 also accepts any destination port.
        assert_eq!(
            parse_udp_beacon_frame(&bcast_frame[..bcast_len], 0, None, Some(MAGIC)),
            Some(b1)
        );

        let b2 = rx
            .ingest_ethernet_frame(&subnet_frame[..subnet_len], 200)
            .unwrap();
        assert_eq!(b2.dst_mac, MacAddr::BROADCAST);
        assert_eq!(b2.dst_ip, subnet_ip);
        assert_eq!(b2.payload, payload);

        let b3 = rx
            .ingest_ethernet_frame(&mcast_frame[..mcast_len], 300)
            .unwrap();
        assert_eq!(b3.dst_mac, ipv4_multicast_mac(MCAST_IP).unwrap());
        assert_eq!(b3.dst_ip, MCAST_IP);
        assert_eq!(b3.payload, payload);

        // Unicast is rejected when target_filter is None.
        assert_eq!(
            rx.ingest_ethernet_frame(&unicast_frame[..unicast_len], 350),
            None
        );
        assert_eq!(
            parse_udp_beacon_frame(&unicast_frame[..unicast_len], 5_800, None, Some(MAGIC)),
            None
        );

        // Explicit Unicast target filter accepts the matching unicast frame and rejects multicast.
        let unicast_target = BeaconTarget::Unicast {
            dst_mac: DST_MAC,
            dst_ip: unicast_ip,
        };
        rx.set_target_filter(Some(unicast_target));
        let b4 = rx
            .ingest_ethernet_frame(&unicast_frame[..unicast_len], 400)
            .unwrap();
        assert_eq!(b4.dst_mac, DST_MAC);
        assert_eq!(b4.dst_ip, unicast_ip);
        assert_eq!(b4.src_port, 40_004);
        assert_eq!(b4.payload, payload);
        assert_eq!(
            parse_udp_beacon_frame(
                &unicast_frame[..unicast_len],
                5_800,
                Some(unicast_target),
                Some(MAGIC),
            ),
            Some(b4)
        );
        assert_eq!(
            rx.ingest_ethernet_frame(&mcast_frame[..mcast_len], 450),
            None
        );

        assert_eq!(
            rx.stats(),
            BeaconRxStats {
                frames_accepted: 4,
                bytes_received: (payload.len() as u32) * 4,
                rejected_port_or_dest: 2,
                rejected_magic: 0,
                rejected_malformed: 0,
                last_rx_ms: 400,
                last_payload_len: payload.len() as u16,
                last_src_ip: SRC_IP,
            }
        );

        rx.reset_stats();
        assert_eq!(rx.stats(), BeaconRxStats::zero());
    }

    #[test]
    fn rx_rejection_classification_and_non_udp_passthrough() {
        const MAGIC: [u8; 4] = *b"DHB1";
        let mut rx = UdpBroadcastBeaconRx::new(5_800).with_magic_prefix(MAGIC);
        let mut frame = [0u8; 160];

        // 1. Non-IPv4 ARP frame is ignored cleanly without incrementing any rejection counter.
        let arp = ArpPacket {
            opcode: ArpOpcode::Request,
            sender_mac: SRC_MAC,
            sender_ip: SRC_IP,
            target_mac: MacAddr::ZERO,
            target_ip: Ipv4Addr::new(192, 168, 10, 1),
        };
        let arp_len = build_eth_arp_frame(SRC_MAC, MacAddr::BROADCAST, &arp, &mut frame).unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..arp_len], 10), None);
        assert_eq!(rx.stats(), BeaconRxStats::zero());

        // 2. Valid IPv4 ICMPv4 frame is ignored cleanly without incrementing any rejection counter.
        let icmp_len = build_eth_ipv4_packet(
            SRC_MAC,
            MacAddr::BROADCAST,
            SRC_IP,
            Ipv4Addr::BROADCAST,
            IP_PROTO_ICMPV4,
            IPV4_DEFAULT_TTL,
            1,
            &[8, 0, 0xF7, 0xFF, 0, 0, 0, 0],
            &mut frame,
        )
        .unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..icmp_len], 20), None);
        assert_eq!(rx.stats(), BeaconRxStats::zero());

        // 3. Wrong UDP port -> rejected_port_or_dest.
        let wrong_port_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_801,
            5_801,
            BeaconTarget::LimitedBroadcast,
            1,
            2,
            b"DHB1ok",
            &mut frame,
        )
        .unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..wrong_port_len], 30), None);
        assert_eq!(
            parse_udp_beacon_frame(&frame[..wrong_port_len], 5_800, None, Some(MAGIC)),
            None
        );

        // 4. Broadcast MAC with multicast IP (invalid RFC 1112 mapping) -> rejected_port_or_dest.
        let bad_mcast_params =
            UdpFrameParams::new(SRC_MAC, MacAddr::BROADCAST, SRC_IP, MCAST_IP, 5_800, 5_800);
        let bad_mcast_len = build_eth_ipv4_udp(&bad_mcast_params, b"DHB1bad", &mut frame).unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..bad_mcast_len], 40), None);

        // 5. Wrong 4-byte magic prefix and too-short payload -> rejected_magic.
        let bad_magic_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_800,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            3,
            b"NOPE-payload",
            &mut frame,
        )
        .unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..bad_magic_len], 50), None);
        assert_eq!(
            parse_udp_beacon_frame(&frame[..bad_magic_len], 5_800, None, Some(MAGIC)),
            None
        );

        let short_magic_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_800,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            4,
            b"DHB",
            &mut frame,
        )
        .unwrap();
        assert_eq!(
            rx.ingest_ethernet_frame(&frame[..short_magic_len], 60),
            None
        );

        // 6. Malformed frames: truncated (<14 bytes), bad UDP checksum, IPv4 fragment, empty UDP.
        assert_eq!(rx.ingest_ethernet_frame(&[0u8; 8], 70), None);

        let csum_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_800,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            5,
            b"DHB1csum",
            &mut frame,
        )
        .unwrap();
        frame[csum_len - 1] ^= 0xFF;
        assert_eq!(rx.ingest_ethernet_frame(&frame[..csum_len], 80), None);

        let frag_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_800,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            6,
            b"DHB1frag",
            &mut frame,
        )
        .unwrap();
        // Set MF flag (0x2000) and recompute IPv4 header checksum.
        frame[ETHERNET_HEADER_LEN + 6..ETHERNET_HEADER_LEN + 8]
            .copy_from_slice(&0x2000u16.to_be_bytes());
        frame[ETHERNET_HEADER_LEN + 10] = 0;
        frame[ETHERNET_HEADER_LEN + 11] = 0;
        let ip_csum = internet_checksum(
            &frame[ETHERNET_HEADER_LEN..ETHERNET_HEADER_LEN + IPV4_MIN_HEADER_LEN],
        )
        .to_be_bytes();
        frame[ETHERNET_HEADER_LEN + 10] = ip_csum[0];
        frame[ETHERNET_HEADER_LEN + 11] = ip_csum[1];
        assert_eq!(rx.ingest_ethernet_frame(&frame[..frag_len], 90), None);
        assert_eq!(
            parse_udp_beacon_frame(&frame[..frag_len], 5_800, None, Some(MAGIC)),
            None
        );

        let empty_params = UdpFrameParams::new(
            SRC_MAC,
            MacAddr::BROADCAST,
            SRC_IP,
            Ipv4Addr::BROADCAST,
            5_800,
            5_800,
        );
        let empty_len = build_eth_ipv4_udp(&empty_params, &[], &mut frame).unwrap();
        assert_eq!(rx.ingest_ethernet_frame(&frame[..empty_len], 100), None);
        assert_eq!(
            parse_udp_beacon_frame(&frame[..empty_len], 5_800, None, None),
            None
        );

        assert_eq!(
            rx.stats(),
            BeaconRxStats {
                frames_accepted: 0,
                bytes_received: 0,
                rejected_port_or_dest: 2,
                rejected_magic: 2,
                rejected_malformed: 4,
                last_rx_ms: 0,
                last_payload_len: 0,
                last_src_ip: Ipv4Addr::UNSPECIFIED,
            }
        );

        // Clearing magic prefix allows non-magic payload through.
        rx.set_magic_prefix(None);
        let plain_len = build_udp_beacon_frame(
            SRC_MAC,
            SRC_IP,
            5_800,
            5_800,
            BeaconTarget::LimitedBroadcast,
            1,
            7,
            b"NOPE-payload",
            &mut frame,
        )
        .unwrap();
        let accepted = rx.ingest_ethernet_frame(&frame[..plain_len], 110).unwrap();
        assert_eq!(accepted.payload, b"NOPE-payload");
        assert_eq!(rx.stats().frames_accepted, 1);
        assert_eq!(rx.stats().last_rx_ms, 110);
        assert_eq!(rx.stats().last_src_ip, SRC_IP);
    }
}
