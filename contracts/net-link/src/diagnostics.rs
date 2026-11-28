//! Zero-allocation `#![no_std]` aggregated network stack diagnostics and registry telemetry sync.
//!
//! [`NetStackDiagnostics`] collects live snapshots from [`LinkFlapStats`], [`ArpNeighborCache`],
//! [`LanDiscoveryService`], [`SntpClockClient`], [`UdpTelemetryEmitter`],
//! [`UdpTelemetryReceiver`], and [`UdpSyslogEmitter`], computes a deterministic pure-integer link
//! health score in `0..=1000` permille and [`DeviceHealth`] classification, and writes standard
//! metrics into [`McuDeviceRegistry`] without heap allocation, floating-point arithmetic, 64-bit
//! division, or `unsafe` code.

use crate::LinkFlapStats;
use crate::arp_cache::ArpNeighborCache;
use crate::lan_discovery::LanDiscoveryService;
use crate::sntp_client::{SntpClientStats, SntpClockClient};
use crate::syslog::{SyslogEmitterStats, UdpSyslogEmitter};
use crate::telemetry_udp::{
    TelemetryRxStats, UdpTelemetryEmitter, UdpTelemetryReceiver, UdpTelemetryStats,
};
use lemnos_contract_mcu_registry::{DeviceEntry, DeviceHealth, McuDeviceRegistry, MetricKey};
use lemnos_core::{Result, Status};

/// Maximum link health score in permille (`1000` = 100.0% healthy).
pub const NET_HEALTH_MAX_PERMILLE: u16 = 1_000;

/// Link health threshold in permille separating [`DeviceHealth::Healthy`] from
/// [`DeviceHealth::Degraded`] (`750` = 75.0%).
///
/// An up link with [`NetStackDiagnostics::link_health_permille`] `>= 750` reports
/// [`DeviceHealth::Healthy`]; scores strictly below `750` report [`DeviceHealth::Degraded`].
pub const NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE: u16 = 750;

/// Custom [`MetricKey`] storing [`NetStackDiagnostics::link_health_permille`] (`0..=1000`).
pub const METRIC_LINK_HEALTH_PERMILLE: MetricKey = MetricKey::Custom("link_health_permille");

/// Custom [`MetricKey`] storing [`LinkFlapStats::flap_count`] (clamped to `i32::MAX`).
pub const METRIC_LINK_FLAPS: MetricKey = MetricKey::Custom("link_flaps");

/// Custom [`MetricKey`] storing [`NetStackDiagnostics::arp_neighbors`].
pub const METRIC_ARP_NEIGHBORS: MetricKey = MetricKey::Custom("arp_neighbors");

/// Custom [`MetricKey`] storing [`NetStackDiagnostics::discovery_peers`].
pub const METRIC_DISCOVERY_PEERS: MetricKey = MetricKey::Custom("discovery_peers");

const LOSS_PENALTY_CAP_PERMILLE: u16 = 500;
const FLAP_PENALTY_WEIGHT_PERMILLE: u32 = 50;
const FLAP_PENALTY_CAP_PERMILLE: u32 = 250;
const LINK_ERROR_PENALTY_WEIGHT_PERMILLE: u32 = 10;
const LINK_ERROR_PENALTY_CAP_PERMILLE: u32 = 150;
const PROTOCOL_FAULT_PENALTY_WEIGHT_PERMILLE: u32 = 5;
const PROTOCOL_FAULT_PENALTY_CAP_PERMILLE: u32 = 100;

/// Point-in-time aggregated diagnostics across the `#![no_std]` network stack.
///
/// Combines carrier flap/error telemetry, active ARP neighbor and LAN discovery peer counts, and
/// cumulative counters from SNTP, UDP telemetry TX/RX, and UDP syslog subsystems into a single
/// `Copy` snapshot with deterministic integer health scoring and [`McuDeviceRegistry`] sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NetStackDiagnostics {
    /// Carrier state, transition counts, uptime, and link-layer traffic/error counters.
    pub link: LinkFlapStats,
    /// Number of active (non-expired) ARP neighbors captured from [`ArpNeighborCache`].
    pub arp_neighbors: u16,
    /// Number of active (non-expired) peers captured from [`LanDiscoveryService`].
    pub discovery_peers: u16,
    /// Cumulative SNTPv4 client synchronization statistics.
    pub sntp: SntpClientStats,
    /// Cumulative UDP telemetry emitter statistics.
    pub telemetry_tx: UdpTelemetryStats,
    /// Cumulative UDP telemetry receiver statistics.
    pub telemetry_rx: TelemetryRxStats,
    /// Cumulative UDP syslog emitter statistics.
    pub syslog: SyslogEmitterStats,
}

impl NetStackDiagnostics {
    /// Returns a zeroed diagnostics snapshot usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            link: LinkFlapStats::new(),
            arp_neighbors: 0,
            discovery_peers: 0,
            sntp: SntpClientStats::zero(),
            telemetry_tx: UdpTelemetryStats::zero(),
            telemetry_rx: TelemetryRxStats::zero(),
            syslog: SyslogEmitterStats::zero(),
        }
    }

    /// Replaces [`Self::link`] in a `const`-compatible builder chain.
    pub const fn with_link(mut self, link: LinkFlapStats) -> Self {
        self.link = link;
        self
    }

    /// Replaces [`Self::arp_neighbors`] in a `const`-compatible builder chain.
    pub const fn with_arp_neighbors(mut self, count: u16) -> Self {
        self.arp_neighbors = count;
        self
    }

    /// Replaces [`Self::discovery_peers`] in a `const`-compatible builder chain.
    pub const fn with_discovery_peers(mut self, count: u16) -> Self {
        self.discovery_peers = count;
        self
    }

    /// Replaces [`Self::sntp`] in a `const`-compatible builder chain.
    pub const fn with_sntp(mut self, sntp: SntpClientStats) -> Self {
        self.sntp = sntp;
        self
    }

    /// Replaces [`Self::telemetry_tx`] in a `const`-compatible builder chain.
    pub const fn with_telemetry_tx(mut self, tx: UdpTelemetryStats) -> Self {
        self.telemetry_tx = tx;
        self
    }

    /// Replaces [`Self::telemetry_rx`] in a `const`-compatible builder chain.
    pub const fn with_telemetry_rx(mut self, rx: TelemetryRxStats) -> Self {
        self.telemetry_rx = rx;
        self
    }

    /// Replaces [`Self::syslog`] in a `const`-compatible builder chain.
    pub const fn with_syslog(mut self, syslog: SyslogEmitterStats) -> Self {
        self.syslog = syslog;
        self
    }

    /// Captures the active (non-expired) neighbor count from `cache` at wrap-safe monotonic
    /// timestamp `now_ms`, clamping to `u16::MAX`.
    pub fn capture_arp<const N: usize>(&mut self, cache: &ArpNeighborCache<N>, now_ms: u32) {
        self.arp_neighbors = u16::try_from(cache.active_len(now_ms)).unwrap_or(u16::MAX);
    }

    /// Captures the active (non-expired) peer count from `svc` at monotonic timestamp `now_ms`,
    /// clamping to `u16::MAX`.
    pub fn capture_discovery<const N: usize>(
        &mut self,
        svc: &LanDiscoveryService<'_, N>,
        now_ms: u64,
    ) {
        self.discovery_peers = u16::try_from(svc.peers().len(now_ms)).unwrap_or(u16::MAX);
    }

    /// Captures cumulative statistics from `client`.
    pub fn capture_sntp(&mut self, client: &SntpClockClient) {
        self.sntp = client.stats();
    }

    /// Captures cumulative statistics from `emitter`.
    pub fn capture_telemetry_tx(&mut self, emitter: &UdpTelemetryEmitter) {
        self.telemetry_tx = emitter.stats();
    }

    /// Captures cumulative statistics from `receiver`.
    pub fn capture_telemetry_rx<const N: usize>(&mut self, receiver: &UdpTelemetryReceiver<N>) {
        self.telemetry_rx = receiver.stats();
    }

    /// Captures cumulative statistics from `emitter`.
    pub fn capture_syslog(&mut self, emitter: &UdpSyslogEmitter<'_>) {
        self.syslog = emitter.stats();
    }

    /// Returns the saturating sum of all error, drop, timeout, and rate-limit counters across the
    /// captured subsystems.
    ///
    /// Sums:
    /// - `link.counters.total_errors()`
    /// - `sntp.timed_out` and `sntp.rejected`
    /// - `telemetry_tx.rate_limited` and `telemetry_tx.encode_failed`
    /// - `telemetry_rx.lost_packets`, `telemetry_rx.rejected_crc`, `telemetry_rx.rejected_format`,
    ///   and `telemetry_rx.dropped_stream_table_full`
    /// - `syslog.rate_limited` and `syslog.encode_failed`
    pub const fn total_error_events(&self) -> u32 {
        self.link
            .counters
            .total_errors()
            .saturating_add(self.sntp.timed_out)
            .saturating_add(self.sntp.rejected)
            .saturating_add(self.telemetry_tx.rate_limited)
            .saturating_add(self.telemetry_tx.encode_failed)
            .saturating_add(self.telemetry_rx.lost_packets)
            .saturating_add(self.telemetry_rx.rejected_crc)
            .saturating_add(self.telemetry_rx.rejected_format)
            .saturating_add(self.telemetry_rx.dropped_stream_table_full)
            .saturating_add(self.syslog.rate_limited)
            .saturating_add(self.syslog.encode_failed)
    }

    /// Computes a deterministic pure-integer link health score in `0..=1000` permille
    /// (`1000` = pristine healthy link, `0` = offline or severely degraded).
    ///
    /// Formula (using only saturating 16-bit and 32-bit integer arithmetic):
    /// 1. If `!self.link.link_up`, returns `0`.
    /// 2. Starts from `1000` ([`NET_HEALTH_MAX_PERMILLE`]).
    /// 3. Subtracts telemetry RX packet-loss penalty: `telemetry_rx.loss_permille() / 2`, capped
    ///    at `500`.
    /// 4. Subtracts link-flap penalty: `link.down_transitions * 50`, capped at `250`.
    /// 5. Subtracts link-error penalty: `link.counters.total_errors() * 10`, capped at `150`.
    /// 6. Subtracts protocol-fault penalty:
    ///    `(sntp.rejected + sntp.timed_out + telemetry_rx.rejected_crc +
    ///    telemetry_rx.rejected_format + telemetry_tx.rate_limited + syslog.rate_limited) * 5`,
    ///    capped at `100`.
    /// 7. Combines all deductions with saturating subtraction so the result always lies in
    ///    `0..=1000`.
    pub const fn link_health_permille(&self) -> u16 {
        if !self.link.link_up {
            return 0;
        }

        let raw_loss = self.telemetry_rx.loss_permille() / 2;
        let loss_penalty = if raw_loss > LOSS_PENALTY_CAP_PERMILLE {
            LOSS_PENALTY_CAP_PERMILLE
        } else {
            raw_loss
        };

        let raw_flap = self
            .link
            .down_transitions
            .saturating_mul(FLAP_PENALTY_WEIGHT_PERMILLE);
        let flap_penalty = if raw_flap > FLAP_PENALTY_CAP_PERMILLE {
            FLAP_PENALTY_CAP_PERMILLE as u16
        } else {
            raw_flap as u16
        };

        let raw_link_err = self
            .link
            .counters
            .total_errors()
            .saturating_mul(LINK_ERROR_PENALTY_WEIGHT_PERMILLE);
        let link_err_penalty = if raw_link_err > LINK_ERROR_PENALTY_CAP_PERMILLE {
            LINK_ERROR_PENALTY_CAP_PERMILLE as u16
        } else {
            raw_link_err as u16
        };

        let proto_faults = self
            .sntp
            .rejected
            .saturating_add(self.sntp.timed_out)
            .saturating_add(self.telemetry_rx.rejected_crc)
            .saturating_add(self.telemetry_rx.rejected_format)
            .saturating_add(self.telemetry_tx.rate_limited)
            .saturating_add(self.syslog.rate_limited);
        let raw_proto = proto_faults.saturating_mul(PROTOCOL_FAULT_PENALTY_WEIGHT_PERMILLE);
        let proto_penalty = if raw_proto > PROTOCOL_FAULT_PENALTY_CAP_PERMILLE {
            PROTOCOL_FAULT_PENALTY_CAP_PERMILLE as u16
        } else {
            raw_proto as u16
        };

        NET_HEALTH_MAX_PERMILLE
            .saturating_sub(loss_penalty)
            .saturating_sub(flap_penalty)
            .saturating_sub(link_err_penalty)
            .saturating_sub(proto_penalty)
    }

    /// Maps this snapshot to a [`DeviceHealth`] state.
    ///
    /// - `!self.link.link_up` -> [`DeviceHealth::Offline`]
    /// - `self.link_health_permille() >= NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE` (`750`) ->
    ///   [`DeviceHealth::Healthy`]
    /// - Otherwise -> [`DeviceHealth::Degraded`]
    pub const fn device_health(&self) -> DeviceHealth {
        if !self.link.link_up {
            DeviceHealth::Offline
        } else if self.link_health_permille() >= NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE {
            DeviceHealth::Healthy
        } else {
            DeviceHealth::Degraded
        }
    }

    /// Writes computed health and stack metrics into `entry`.
    ///
    /// Updates `entry.set_health(self.device_health())` and writes 6 metric slots:
    /// - [`MetricKey::LinkUp`] (`0` or `1`)
    /// - [`MetricKey::ErrorCount`] ([`Self::total_error_events`] clamped to `i32::MAX`)
    /// - [`METRIC_LINK_HEALTH_PERMILLE`] (`0..=1000`)
    /// - [`METRIC_LINK_FLAPS`] ([`LinkFlapStats::flap_count`] clamped to `i32::MAX`)
    /// - [`METRIC_ARP_NEIGHBORS`] (`0..=65535`)
    /// - [`METRIC_DISCOVERY_PEERS`] (`0..=65535`)
    ///
    /// Because [`MetricKey::LinkUp`] and [`MetricKey::ErrorCount`] are shared with
    /// [`crate::NetLinkSnapshot::sync_to_entry`], both methods together use all 8 slots of
    /// [`lemnos_contract_mcu_registry::MAX_METRICS`].
    pub fn sync_to_entry(&self, entry: &mut DeviceEntry) -> Result<()> {
        entry.set_health(self.device_health());
        entry.set_metric(MetricKey::LinkUp, i32::from(self.link.link_up))?;
        let errors = self.total_error_events().min(i32::MAX as u32) as i32;
        entry.set_metric(MetricKey::ErrorCount, errors)?;
        entry.set_metric(
            METRIC_LINK_HEALTH_PERMILLE,
            i32::from(self.link_health_permille()),
        )?;
        let flaps = self.link.flap_count().min(i32::MAX as u32) as i32;
        entry.set_metric(METRIC_LINK_FLAPS, flaps)?;
        entry.set_metric(METRIC_ARP_NEIGHBORS, i32::from(self.arp_neighbors))?;
        entry.set_metric(METRIC_DISCOVERY_PEERS, i32::from(self.discovery_peers))?;
        Ok(())
    }

    /// Looks up device `id` in `reg` and synchronizes health and stack metrics into that entry.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when no device with `id` is registered.
    pub fn sync_to_registry<const N: usize>(
        &self,
        id: &str,
        reg: &mut McuDeviceRegistry<N>,
    ) -> Result<()> {
        let entry = reg.get_mut(id).ok_or(Status::NOT_FOUND)?;
        self.sync_to_entry(entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan_discovery::DiscoveryTxKind;
    use crate::mdns::MdnsServiceConfig;
    use crate::responder::{ResponderAction, StaticLinkResponder};
    use crate::sntp_client::SNTP_FRAME_LEN;
    use crate::syslog::{SYSLOG_MAX_FRAME_LEN, SyslogRateLimiter, SyslogSeverity};
    use crate::telemetry_udp::{
        TELEMETRY_UDP_MAX_FRAME_LEN, TelemetryRateLimiter, build_udp_datagram_frame,
    };
    use crate::{Ipv4Addr, LinkState, LinkTransport, MacAddr, NetLinkCounters, NetLinkSnapshot};
    use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor, MAX_METRICS};

    const MAC_A: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x01]);
    const MAC_B: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x02]);
    const MAC_C: MacAddr = MacAddr::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x03]);
    const IP_A: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 1);
    const IP_B: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 2);
    const IP_C: Ipv4Addr = Ipv4Addr::new(10, 42, 7, 3);

    const fn link_up_stats(down_transitions: u32, tx_errors: u32, rx_errors: u32) -> LinkFlapStats {
        LinkFlapStats {
            up_transitions: down_transitions.saturating_add(1),
            down_transitions,
            link_up: true,
            last_change_ms: 1_000,
            total_uptime_ms: 5_000,
            counters: NetLinkCounters {
                tx_bytes: 0,
                rx_bytes: 0,
                tx_frames: 0,
                rx_frames: 0,
                tx_errors,
                rx_errors,
            },
        }
    }

    #[test]
    fn constants_const_construction_and_default() {
        let max_health = NET_HEALTH_MAX_PERMILLE;
        let degraded_threshold = NET_HEALTH_DEGRADED_THRESHOLD_PERMILLE;
        assert_eq!(max_health, 1_000);
        assert_eq!(degraded_threshold, 750);
        assert_eq!(METRIC_LINK_HEALTH_PERMILLE.as_str(), "link_health_permille");
        assert_eq!(METRIC_LINK_FLAPS.as_str(), "link_flaps");
        assert_eq!(METRIC_ARP_NEIGHBORS.as_str(), "arp_neighbors");
        assert_eq!(METRIC_DISCOVERY_PEERS.as_str(), "discovery_peers");

        const ZERO: NetStackDiagnostics = NetStackDiagnostics::zero();
        const ZERO_ERRORS: u32 = ZERO.total_error_events();
        const ZERO_HEALTH_PM: u16 = ZERO.link_health_permille();
        const ZERO_HEALTH: DeviceHealth = ZERO.device_health();

        let zero_errors = ZERO_ERRORS;
        let zero_health_pm = ZERO_HEALTH_PM;
        let zero_health = ZERO_HEALTH;

        assert_eq!(ZERO, NetStackDiagnostics::default());
        assert_eq!(zero_errors, 0);
        assert_eq!(zero_health_pm, 0);
        assert_eq!(zero_health, DeviceHealth::Offline);

        const BUILT: NetStackDiagnostics = NetStackDiagnostics::zero()
            .with_link(link_up_stats(1, 2, 1))
            .with_arp_neighbors(3)
            .with_discovery_peers(2)
            .with_sntp(SntpClientStats {
                sent: 4,
                received: 2,
                timed_out: 1,
                rejected: 1,
                last_rtt_us: 500,
                max_rtt_us: 800,
                last_offset_us: 100,
                max_abs_offset_us: 150,
            })
            .with_telemetry_tx(UdpTelemetryStats {
                emitted: 10,
                rate_limited: 1,
                encode_failed: 2,
                tx_bytes: 1_024,
                last_frame_len: 100,
                max_frame_len: 120,
            })
            .with_telemetry_rx(TelemetryRxStats {
                received: 9,
                lost_packets: 1,
                duplicates: 0,
                out_of_order: 0,
                rejected_crc: 1,
                rejected_format: 1,
                dropped_stream_table_full: 1,
                rx_bytes: 512,
                last_body_len: 64,
                max_body_len: 64,
            })
            .with_syslog(SyslogEmitterStats {
                emitted: 5,
                rate_limited: 1,
                encode_failed: 1,
                last_frame_len: 96,
                max_frame_len: 110,
            });
        const BUILT_ERRORS: u32 = BUILT.total_error_events();
        const BUILT_HEALTH_PM: u16 = BUILT.link_health_permille();
        const BUILT_HEALTH: DeviceHealth = BUILT.device_health();

        let built_errors = BUILT_ERRORS;
        let built_health_pm = BUILT_HEALTH_PM;
        let built_health = BUILT_HEALTH;

        assert_eq!(BUILT.arp_neighbors, 3);
        assert_eq!(BUILT.discovery_peers, 2);
        // 3 link + 1 sntp_to + 1 sntp_rej + 1 tx_rl + 2 tx_enc + 1 lost + 1 crc + 1 fmt +
        // 1 full + 1 sys_rl + 1 sys_enc = 14.
        assert_eq!(built_errors, 14);
        // loss_permille(9, 1) = 100 -> -50; down_transitions=1 -> -50; link_errors=3 -> -30;
        // proto_faults = 1+1+1+1+1+1 = 6 -> -30. 1000 - 50 - 50 - 30 - 30 = 840.
        assert_eq!(built_health_pm, 840);
        assert_eq!(built_health, DeviceHealth::Healthy);
    }

    #[test]
    fn link_health_permille_formula_caps_and_device_health_thresholds() {
        // Link down always yields 0 permille and Offline.
        let offline = NetStackDiagnostics::zero();
        assert_eq!(offline.link_health_permille(), 0);
        assert_eq!(offline.device_health(), DeviceHealth::Offline);

        // Pristine link up yields 1000 permille and Healthy.
        let pristine = NetStackDiagnostics::zero().with_link(link_up_stats(0, 0, 0));
        assert_eq!(pristine.link_health_permille(), 1_000);
        assert_eq!(pristine.device_health(), DeviceHealth::Healthy);

        // Telemetry packet-loss penalty: loss_permille() / 2, capped at 500.
        let loss_400 = pristine.with_telemetry_rx(TelemetryRxStats {
            received: 3,
            lost_packets: 2,
            ..TelemetryRxStats::zero()
        });
        assert_eq!(loss_400.telemetry_rx.loss_permille(), 400);
        assert_eq!(loss_400.link_health_permille(), 800);
        assert_eq!(loss_400.device_health(), DeviceHealth::Healthy);

        // Exact Healthy/Degraded boundary at 750 vs 749 permille.
        let score_750 = pristine.with_telemetry_rx(TelemetryRxStats {
            received: 1,
            lost_packets: 1,
            ..TelemetryRxStats::zero()
        });
        assert_eq!(score_750.telemetry_rx.loss_permille(), 500);
        assert_eq!(score_750.link_health_permille(), 750);
        assert_eq!(score_750.device_health(), DeviceHealth::Healthy);

        let score_749 = pristine.with_telemetry_rx(TelemetryRxStats {
            received: 498,
            lost_packets: 502,
            ..TelemetryRxStats::zero()
        });
        assert_eq!(score_749.telemetry_rx.loss_permille(), 502);
        assert_eq!(score_749.link_health_permille(), 749);
        assert_eq!(score_749.device_health(), DeviceHealth::Degraded);

        let loss_full = pristine.with_telemetry_rx(TelemetryRxStats {
            received: 0,
            lost_packets: 10,
            ..TelemetryRxStats::zero()
        });
        assert_eq!(loss_full.telemetry_rx.loss_permille(), 1_000);
        assert_eq!(loss_full.link_health_permille(), 500);
        assert_eq!(loss_full.device_health(), DeviceHealth::Degraded);

        // Link-flap penalty: 50 per down_transition, capped at 250.
        let flap_2 = NetStackDiagnostics::zero().with_link(link_up_stats(2, 0, 0));
        assert_eq!(flap_2.link_health_permille(), 900);
        let flap_5 = NetStackDiagnostics::zero().with_link(link_up_stats(5, 0, 0));
        assert_eq!(flap_5.link_health_permille(), 750);
        assert_eq!(flap_5.device_health(), DeviceHealth::Healthy);
        let flap_overflow = NetStackDiagnostics::zero().with_link(link_up_stats(u32::MAX, 0, 0));
        assert_eq!(flap_overflow.link_health_permille(), 750);

        // Link-error penalty: 10 per error, capped at 150.
        let err_5 = NetStackDiagnostics::zero().with_link(link_up_stats(0, 3, 2));
        assert_eq!(err_5.link_health_permille(), 950);
        let err_capped =
            NetStackDiagnostics::zero().with_link(link_up_stats(0, u32::MAX, u32::MAX));
        assert_eq!(err_capped.link_health_permille(), 850);

        // Protocol-fault penalty: 5 per fault across the 6 fault counters, capped at 100.
        let faults_6 = pristine
            .with_sntp(SntpClientStats {
                rejected: 1,
                timed_out: 1,
                ..SntpClientStats::zero()
            })
            .with_telemetry_rx(TelemetryRxStats {
                rejected_crc: 1,
                rejected_format: 1,
                ..TelemetryRxStats::zero()
            })
            .with_telemetry_tx(UdpTelemetryStats {
                rate_limited: 1,
                ..UdpTelemetryStats::zero()
            })
            .with_syslog(SyslogEmitterStats {
                rate_limited: 1,
                ..SyslogEmitterStats::zero()
            });
        assert_eq!(faults_6.link_health_permille(), 970);

        let faults_capped = pristine
            .with_sntp(SntpClientStats {
                rejected: u32::MAX,
                timed_out: u32::MAX,
                ..SntpClientStats::zero()
            })
            .with_telemetry_rx(TelemetryRxStats {
                rejected_crc: u32::MAX,
                rejected_format: u32::MAX,
                ..TelemetryRxStats::zero()
            })
            .with_telemetry_tx(UdpTelemetryStats {
                rate_limited: u32::MAX,
                ..UdpTelemetryStats::zero()
            })
            .with_syslog(SyslogEmitterStats {
                rate_limited: u32::MAX,
                ..SyslogEmitterStats::zero()
            });
        assert_eq!(faults_capped.link_health_permille(), 900);
        assert_eq!(faults_capped.total_error_events(), u32::MAX);

        // Worst-case link up saturates cleanly to 0 permille and reports Degraded (not Offline).
        let worst_up = NetStackDiagnostics::zero()
            .with_link(link_up_stats(u32::MAX, u32::MAX, u32::MAX))
            .with_sntp(SntpClientStats {
                rejected: 100,
                timed_out: 100,
                ..SntpClientStats::zero()
            })
            .with_telemetry_rx(TelemetryRxStats {
                received: 0,
                lost_packets: 100,
                rejected_crc: 100,
                rejected_format: 100,
                dropped_stream_table_full: 100,
                ..TelemetryRxStats::zero()
            })
            .with_telemetry_tx(UdpTelemetryStats {
                rate_limited: 100,
                encode_failed: 100,
                ..UdpTelemetryStats::zero()
            })
            .with_syslog(SyslogEmitterStats {
                rate_limited: 100,
                encode_failed: 100,
                ..SyslogEmitterStats::zero()
            });
        assert_eq!(worst_up.link_health_permille(), 0);
        assert_eq!(worst_up.device_health(), DeviceHealth::Degraded);
        assert_eq!(worst_up.total_error_events(), u32::MAX);
    }

    #[test]
    fn capture_from_live_subsystems() {
        // 1. Live ARP neighbor cache: 2 active + 1 expired at now_ms = 500.
        let mut arp: ArpNeighborCache<8> = ArpNeighborCache::with_ttl_ms(1_000);
        arp.upsert_with_ttl(IP_A, MAC_A, 100, 100, false); // expires at 200
        arp.upsert(IP_B, MAC_B, 200, false);
        arp.upsert(IP_C, MAC_C, 300, true);

        // 2. Live LAN discovery service: node_a learns node_b via mDNS announcement.
        let cfg_a =
            MdnsServiceConfig::new("node-a", "_http._tcp", 80, Ipv4Addr::UNSPECIFIED).with_ttl(60);
        let cfg_b = MdnsServiceConfig::new("node-b", "_http._tcp", 8080, Ipv4Addr::UNSPECIFIED)
            .with_ttl(60);
        let mut node_a = LanDiscoveryService::<4>::new(MAC_A, cfg_a);
        let mut node_b = LanDiscoveryService::<4>::new(MAC_B, cfg_b);
        node_a.on_ipv4_ready(IP_A, 1_000);
        node_b.on_ipv4_ready(IP_B, 1_000);
        let mut mdns_buf = [0u8; 512];
        let mut scratch = [0u8; 512];
        let (kind, mdns_len) = node_b.poll_tx(1_000, &mut mdns_buf).unwrap();
        assert_eq!(kind, DiscoveryTxKind::Announcement);
        let _ = node_a.handle_ethernet_frame(&mdns_buf[..mdns_len], 1_000, &mut scratch);

        // 3. Live SNTP client: 1 valid round-trip + 1 timed-out request.
        let mut sntp_client = SntpClockClient::new();
        let mut responder = StaticLinkResponder::new(MAC_B, IP_B).with_sntp(2, *b"LOCL");
        let mut sntp_req = [0u8; SNTP_FRAME_LEN];
        let mut sntp_reply = [0u8; SNTP_FRAME_LEN];
        let t1 = 1_764_315_142_000_000u64;
        let req_len = sntp_client
            .build_sntp_request_frame(MAC_A, MAC_B, IP_A, IP_B, t1, 1_000, &mut sntp_req)
            .unwrap();
        let ResponderAction::Reply(reply_len) =
            responder.handle_ethernet_frame(&sntp_req[..req_len], t1 + 1_500, &mut sntp_reply)
        else {
            panic!("expected SNTP reply");
        };
        assert!(
            sntp_client
                .ingest_ethernet_frame(&sntp_reply[..reply_len], t1 + 400, 1_400)
                .is_some()
        );
        let _ = sntp_client
            .build_sntp_request_frame(
                MAC_A,
                MAC_B,
                IP_A,
                IP_B,
                t1 + 5_000_000,
                5_000,
                &mut sntp_req,
            )
            .unwrap();
        assert!(sntp_client.expire_timeout(2_505_000, 2_000_000));

        // 4. Live UDP telemetry emitter & receiver: 1 rate-limited emit, 1 dropped seq gap, and
        //    1 malformed datagram.
        let mut telem_tx = UdpTelemetryEmitter::new(MAC_A, MAC_B, IP_A, IP_B, 49_200, 5_900)
            .with_seq(1)
            .with_rate_limiter(TelemetryRateLimiter::new(2, 100));
        let mut telem_rx: UdpTelemetryReceiver<4> =
            UdpTelemetryReceiver::new(5_900).with_local_ip(IP_B);
        let mut frame0 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut frame1 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut frame3 = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let mut drop_buf = [0u8; TELEMETRY_UDP_MAX_FRAME_LEN];
        let n0 = telem_tx.emit(10_000, b"pkt-0", 100, &mut frame0).unwrap();
        let n1 = telem_tx.emit(20_000, b"pkt-1", 100, &mut frame1).unwrap();
        assert_eq!(
            telem_tx.emit(25_000, b"busy", 100, &mut drop_buf),
            Err(Status::BUSY)
        );
        // Refill 2 tokens at t = 300: emit seq 2 (dropped on wire) and seq 3 (delivered).
        let _ = telem_tx
            .emit(30_000, b"lost-2", 300, &mut drop_buf)
            .unwrap();
        let n3 = telem_tx.emit(40_000, b"pkt-3", 300, &mut frame3).unwrap();

        assert!(telem_rx.ingest_ethernet_frame(&frame0[..n0]).is_some());
        assert!(telem_rx.ingest_ethernet_frame(&frame1[..n1]).is_some());
        assert!(telem_rx.ingest_ethernet_frame(&frame3[..n3]).is_some());
        let bad_fmt_len = build_udp_datagram_frame(
            MAC_A,
            MAC_B,
            IP_A,
            IP_B,
            49_200,
            5_900,
            b"short",
            &mut drop_buf,
        )
        .unwrap();
        assert!(
            telem_rx
                .ingest_ethernet_frame(&drop_buf[..bad_fmt_len])
                .is_none()
        );

        // 5. Live UDP syslog emitter: 1 emitted + 1 rate-limited.
        let mut syslog = UdpSyslogEmitter::new(MAC_A, MAC_B, IP_A, IP_B, "node-a", "net")
            .with_rate_limiter(SyslogRateLimiter::new(1, 250));
        let mut syslog_buf = [0u8; SYSLOG_MAX_FRAME_LEN];
        assert!(
            syslog
                .emit(SyslogSeverity::Notice, "link up", 100, &mut syslog_buf)
                .is_some()
        );
        assert!(
            syslog
                .emit(SyslogSeverity::Warning, "throttled", 100, &mut syslog_buf)
                .is_none()
        );

        // 6. Link flap stats: came up once, 1 RX error.
        let mut link = LinkFlapStats::new();
        link.record_state(true, 100);
        link.record_rx_error();

        let mut diag = NetStackDiagnostics::zero().with_link(link);
        diag.capture_arp(&arp, 500);
        diag.capture_discovery(&node_a, 1_000);
        diag.capture_sntp(&sntp_client);
        diag.capture_telemetry_tx(&telem_tx);
        diag.capture_telemetry_rx(&telem_rx);
        diag.capture_syslog(&syslog);

        assert_eq!(diag.arp_neighbors, 2);
        assert_eq!(diag.discovery_peers, 1);
        assert_eq!(diag.sntp, sntp_client.stats());
        assert_eq!(diag.telemetry_tx, telem_tx.stats());
        assert_eq!(diag.telemetry_rx, telem_rx.stats());
        assert_eq!(diag.syslog, syslog.stats());

        // Errors: 1 link_rx + 1 sntp_to + 1 tx_rl + 1 rx_lost + 1 rx_fmt + 1 syslog_rl = 6.
        assert_eq!(diag.total_error_events(), 6);
        // loss_permille(3, 1) = 250 -> -125; flaps=0 -> 0; link_errors=1 -> -10;
        // proto_faults = 1 sntp_to + 1 rx_fmt + 1 tx_rl + 1 syslog_rl = 4 -> -20.
        // 1000 - 125 - 10 - 20 = 845 -> Healthy.
        assert_eq!(diag.link_health_permille(), 845);
        assert_eq!(diag.device_health(), DeviceHealth::Healthy);

        // After discovery peer TTL expires (60s = 60_000 ms), capture_discovery sees 0 peers.
        diag.capture_discovery(&node_a, 61_001);
        assert_eq!(diag.discovery_peers, 0);
    }

    #[test]
    fn sync_to_entry_and_registry() {
        let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )
        .unwrap();

        let offline = NetStackDiagnostics::zero();
        assert_eq!(
            offline.sync_to_registry("unknown", &mut reg),
            Err(Status::NOT_FOUND)
        );
        offline.sync_to_registry("eth0", &mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Offline);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));
        assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(0));
        assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(0));
        assert_eq!(entry.metric(METRIC_ARP_NEIGHBORS), Some(0));
        assert_eq!(entry.metric(METRIC_DISCOVERY_PEERS), Some(0));

        // Combine NetLinkSnapshot::sync_to_registry and NetStackDiagnostics::sync_to_registry on
        // the same entry: all 8 MAX_METRICS slots fit without overflow.
        let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
        snap.state = LinkState::Up;
        snap.speed_mbps = 100;
        snap.full_duplex = true;
        snap.sync_to_registry(&mut reg).unwrap();

        let healthy = NetStackDiagnostics::zero()
            .with_link(link_up_stats(1, 2, 0))
            .with_arp_neighbors(4)
            .with_discovery_peers(3);
        healthy.sync_to_registry("eth0", &mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.metrics().len(), MAX_METRICS);
        assert_eq!(entry.health(), DeviceHealth::Healthy);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(2));
        // down_transitions=1 (-50), link_errors=2 (-20) -> 930.
        assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(930));
        assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(3));
        assert_eq!(entry.metric(METRIC_ARP_NEIGHBORS), Some(4));
        assert_eq!(entry.metric(METRIC_DISCOVERY_PEERS), Some(3));

        // Saturated counts clamp safely to i32::MAX.
        let degraded = NetStackDiagnostics::zero()
            .with_link(link_up_stats(u32::MAX, u32::MAX, 1))
            .with_telemetry_rx(TelemetryRxStats {
                received: 0,
                lost_packets: 10,
                ..TelemetryRxStats::zero()
            });
        degraded.sync_to_registry("eth0", &mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Degraded);
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(i32::MAX));
        assert_eq!(entry.metric(METRIC_LINK_FLAPS), Some(i32::MAX));
        // loss(-500) + flaps(-250) + link_errors(-150) = -900 -> 100.
        assert_eq!(entry.metric(METRIC_LINK_HEALTH_PERMILLE), Some(100));

        // Entry already holding MAX_METRICS unrelated keys returns Status::NO_MEMORY.
        reg.register(DeviceDescriptor::new("full0", DeviceClass::Generic, "test"))
            .unwrap();
        let full_entry = reg.get_mut("full0").unwrap();
        let names = ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7"];
        for name in names {
            full_entry.set_metric(MetricKey::Custom(name), 1).unwrap();
        }
        assert_eq!(healthy.sync_to_entry(full_entry), Err(Status::NO_MEMORY));
    }
}
