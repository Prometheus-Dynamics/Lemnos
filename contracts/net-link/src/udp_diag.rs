//! Zero-allocation `#![no_std]` UDP diagnostic responder for `"PING"`, `"HLTH"`, and `"PEER"`
//! probes.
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
//!
//! Uses no heap allocation, `core::fmt`, floating-point math, 64-bit division, variable 64-bit
//! shifts, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::health::{LAN_HEALTH_BEACON_LEN, LanHealthSnapshot, encode_lan_health_beacon};
use crate::health_peers::LanHealthFleetSummary;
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

/// Four-byte magic prefix for compact binary LAN fleet-peer summary payloads (`"NLP1"`).
pub const LAN_FLEET_PEERS_MAGIC: [u8; 4] = *b"NLP1";

/// Wire format version for `"NLP1"` LAN fleet-peer summary payloads (`1`).
pub const LAN_FLEET_PEERS_VERSION: u8 = 1;

/// Fixed wire length in bytes of an `"NLP1"` LAN fleet-peer summary payload (`48`).
pub const LAN_FLEET_PEERS_WIRE_LEN: usize = 48;

/// Flag bit indicating that a [`crate::LanHealthPeerTable`] is installed and tracking peers.
pub const LAN_FLEET_PEERS_FLAG_TRACKER_ENABLED: u8 = 1 << 0;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"PONG"` reply frame (`46`).
pub const UDP_DIAG_PING_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + 4;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLH1"` health reply frame (`106`).
pub const UDP_DIAG_HEALTH_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_HEALTH_BEACON_LEN;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLP1"` fleet-peer reply frame
/// (`90`).
pub const UDP_DIAG_PEER_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_FLEET_PEERS_WIRE_LEN;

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

/// Saturating counters recorded by [`UdpDiagResponder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct UdpDiagStats {
    /// Total `"PONG"` reply frames emitted in response to `"PING"` probes.
    pub ping_replies_sent: u32,
    /// Total `"NLH1"` health beacon reply frames emitted in response to `"HLTH"` probes.
    pub health_replies_sent: u32,
    /// Total `"NLP1"` fleet-peer summary reply frames emitted in response to `"PEER"` probes.
    pub peer_replies_sent: u32,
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
            unknown_commands: 0,
            malformed_requests: 0,
            buffer_too_small: 0,
        }
    }

    /// Returns the saturating sum of [`Self::ping_replies_sent`], [`Self::health_replies_sent`],
    /// and [`Self::peer_replies_sent`].
    pub const fn total_replies_sent(&self) -> u32 {
        self.ping_replies_sent
            .saturating_add(self.health_replies_sent)
            .saturating_add(self.peer_replies_sent)
    }
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`UdpDiagResponder::handle_ethernet_frame`] or
/// [`UdpDiagResponder::handle_ethernet_frame_with_peers`].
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
    /// Received a valid 4-byte request carrying an unknown command.
    UnknownCommand,
    /// Received a request on this responder's port with invalid IPv4/UDP fields or payload length.
    Malformed,
}

/// Zero-allocation `#![no_std]` UDP diagnostic responder answering `"PING"`, `"HLTH"`, and
/// `"PEER"` requests.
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
    /// Delegates to [`Self::handle_ethernet_frame_with_peers`] with `now_ms = health.captured_ms as u32`
    /// and `fleet = None`.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        health: &LanHealthSnapshot,
        out: &mut [u8],
    ) -> Result<UdpDiagRxEvent> {
        self.handle_ethernet_frame_with_peers(
            frame,
            local_mac,
            local_ip,
            health.captured_ms as u32,
            health,
            None,
            out,
        )
    }

    /// Processes an untrusted incoming Ethernet II frame with an optional fleet-peer health
    /// summary and writes any unicast reply into `out`.
    ///
    /// Returns:
    /// - `Ok(UdpDiagRxEvent::Ignored)` when disabled, non-UDP, self-originated, or not addressed
    ///   to `(local_mac, local_ip)` (or limited broadcast when enabled).
    /// - `Ok(UdpDiagRxEvent::PingReply(len))` when a `"PONG"` reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::HealthReply(len))` when an `"NLH1"` health beacon reply was written
    ///   to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::PeerReply(len))` when an `"NLP1"` fleet-peer summary reply was
    ///   written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::UnknownCommand)` for valid 4-byte payloads other than `"PING"`,
    ///   `"HLTH"`, or `"PEER"`.
    /// - `Ok(UdpDiagRxEvent::Malformed)` for fragmented packets, invalid source ports/IPs, or
    ///   non-4-byte payloads.
    /// - `Err(Status::BUFFER_TOO_SMALL)` when a valid reply does not fit in `out`.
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
        for cmd in [b"STAT", b"ping", b"PONG"] {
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
        assert_eq!(resp.stats().total_replies_sent(), 5);
    }
}
