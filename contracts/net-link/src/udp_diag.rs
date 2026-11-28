//! Zero-allocation `#![no_std]` UDP diagnostic responder for `"PING"` and `"HLTH"` probes.
//!
//! [`UdpDiagResponder`] inspects incoming Ethernet II + IPv4 + UDP frames addressed to a
//! configured diagnostic port (default [`DEFAULT_UDP_DIAG_PORT`], `5811`) and writes unicast
//! replies directly into a caller-provided buffer:
//!
//! - `"PING"` (`4` bytes) -> `"PONG"` (`4` bytes).
//! - `"HLTH"` (`4` bytes) -> 64-byte `"NLH1"` [`crate::LanHealthBeacon`] encoded from a
//!   [`LanHealthSnapshot`].
//!
//! Uses no heap allocation, `core::fmt`, floating-point math, 64-bit division, variable 64-bit
//! shifts, or `unsafe` code.

use crate::frame::{
    ETH_IPV4_UDP_HEADER_LEN, UdpFrameParams, build_eth_ipv4_udp, parse_eth_ipv4_udp,
};
use crate::health::{LAN_HEALTH_BEACON_LEN, LanHealthSnapshot, encode_lan_health_beacon};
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

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"PONG"` reply frame (`46`).
pub const UDP_DIAG_PING_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + 4;

/// Fixed wire length in bytes of an Ethernet II + IPv4 + UDP `"NLH1"` health reply frame (`106`).
pub const UDP_DIAG_HEALTH_REPLY_FRAME_LEN: usize = ETH_IPV4_UDP_HEADER_LEN + LAN_HEALTH_BEACON_LEN;

/// Mask covering the IPv4 More Fragments (MF) bit and 13-bit fragment offset field.
const IPV4_FRAG_MASK: u16 = 0x3FFF;

/// Saturating counters recorded by [`UdpDiagResponder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct UdpDiagStats {
    /// Total `"PONG"` reply frames emitted in response to `"PING"` probes.
    pub ping_replies_sent: u32,
    /// Total `"NLH1"` health beacon reply frames emitted in response to `"HLTH"` probes.
    pub health_replies_sent: u32,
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
            unknown_commands: 0,
            malformed_requests: 0,
            buffer_too_small: 0,
        }
    }

    /// Returns the saturating sum of [`Self::ping_replies_sent`] and [`Self::health_replies_sent`].
    pub const fn total_replies_sent(&self) -> u32 {
        self.ping_replies_sent
            .saturating_add(self.health_replies_sent)
    }
}

/// Outcome of processing an incoming Ethernet II frame in
/// [`UdpDiagResponder::handle_ethernet_frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UdpDiagRxEvent {
    /// Frame was not addressed to this responder, was self-originated, or the responder is disabled.
    Ignored,
    /// Encoded a unicast `"PONG"` reply frame of `len` bytes into `out[..len]`.
    PingReply(usize),
    /// Encoded a unicast `"NLH1"` health beacon reply frame of `len` bytes into `out[..len]`.
    HealthReply(usize),
    /// Received a valid 4-byte request carrying an unknown command.
    UnknownCommand,
    /// Received a request on this responder's port with invalid IPv4/UDP fields or payload length.
    Malformed,
}

/// Zero-allocation `#![no_std]` UDP diagnostic responder answering `"PING"` and `"HLTH"` requests.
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
    /// Returns:
    /// - `Ok(UdpDiagRxEvent::Ignored)` when disabled, non-UDP, self-originated, or not addressed
    ///   to `(local_mac, local_ip)` (or limited broadcast when enabled).
    /// - `Ok(UdpDiagRxEvent::PingReply(len))` when a `"PONG"` reply was written to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::HealthReply(len))` when an `"NLH1"` health beacon reply was written
    ///   to `out[..len]`.
    /// - `Ok(UdpDiagRxEvent::UnknownCommand)` for valid 4-byte payloads other than `"PING"` or
    ///   `"HLTH"`.
    /// - `Ok(UdpDiagRxEvent::Malformed)` for fragmented packets, invalid source ports/IPs, or
    ///   non-4-byte payloads.
    /// - `Err(Status::BUFFER_TOO_SMALL)` when a valid reply does not fit in `out`.
    pub fn handle_ethernet_frame(
        &mut self,
        frame: &[u8],
        local_mac: MacAddr,
        local_ip: Ipv4Addr,
        health: &LanHealthSnapshot,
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
}
