//! The `system.netdev/1` contract: Linux network and SocketCAN interface state and counters.
//!
//! Covers Ethernet, USB NCM, Wi-Fi, loopback, and SocketCAN (`ARPHRD_CAN = 280`) interfaces from
//! `/sys/class/net/<iface>` with fixed-point integers and flags so steady-state reads allocate
//! nothing.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::{Decode, Encode, Result, contract};

/// Linux `ARPHRD_CAN` hardware type (`include/uapi/linux/if_arp.h`).
pub const ARPHRD_CAN: u16 = 280;

/// Interface operational state codes (`operstate`).
pub const OPERSTATE_UNKNOWN: u8 = 0;
pub const OPERSTATE_UP: u8 = 1;
pub const OPERSTATE_DOWN: u8 = 2;
pub const OPERSTATE_LOWERLAYERDOWN: u8 = 3;
pub const OPERSTATE_DORMANT: u8 = 4;
pub const OPERSTATE_TESTING: u8 = 5;
pub const OPERSTATE_NOTPRESENT: u8 = 6;

/// SocketCAN controller state codes (0 when not a CAN interface or unavailable).
pub const CAN_STATE_UNKNOWN: u8 = 0;
pub const CAN_STATE_ERROR_ACTIVE: u8 = 1;
pub const CAN_STATE_ERROR_WARNING: u8 = 2;
pub const CAN_STATE_ERROR_PASSIVE: u8 = 3;
pub const CAN_STATE_BUS_OFF: u8 = 4;
pub const CAN_STATE_STOPPED: u8 = 5;
pub const CAN_STATE_SLEEPING: u8 = 6;

/// Network or SocketCAN interface state and traffic counters.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetdevStats {
    /// Encoded `operstate` (`OPERSTATE_*`).
    pub operstate: u8,
    /// Physical link carrier (`carrier == 1`). False when down or unreadable.
    pub carrier: bool,
    /// Linux ARP hardware type (`type`, e.g. `1` Ethernet, `280` CAN, `772` loopback).
    pub if_type: u16,
    /// Link speed in Mbit/s (0 when unknown, down, or not applicable).
    pub speed_mbps: u32,
    /// Interface MTU in bytes.
    pub mtu: u32,
    /// Transmit queue length (`tx_queue_len`).
    pub tx_queue_len: u32,
    /// Cumulative received bytes.
    pub rx_bytes: u64,
    /// Cumulative transmitted bytes.
    pub tx_bytes: u64,
    /// Cumulative received packets or frames.
    pub rx_packets: u64,
    /// Cumulative transmitted packets or frames.
    pub tx_packets: u64,
    /// Cumulative receive errors.
    pub rx_errors: u64,
    /// Cumulative transmit errors.
    pub tx_errors: u64,
    /// Cumulative receive drops.
    pub rx_dropped: u64,
    /// Cumulative transmit drops.
    pub tx_dropped: u64,
    /// True when `if_type == ARPHRD_CAN` (`280`).
    pub is_can: bool,
    /// SocketCAN state (`CAN_STATE_*`; `CAN_STATE_UNKNOWN` when non-CAN or unavailable).
    pub can_state: u8,
    /// SocketCAN TX error counter (0 when non-CAN or unavailable).
    pub can_tx_errors: u32,
    /// SocketCAN RX error counter (0 when non-CAN or unavailable).
    pub can_rx_errors: u32,
    /// SocketCAN bus-off event count (0 when non-CAN or unavailable).
    pub can_bus_off: u32,
}

#[contract("system.netdev", version = 1, kind = "system")]
pub trait SystemNetdev {
    /// Reads operational state, carrier, speed, and traffic counters for the interface.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<NetdevStats>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{Reader, Writer};

    #[test]
    fn netdev_stats_round_trips_through_wire_codec() {
        let sample = NetdevStats {
            operstate: OPERSTATE_UP,
            carrier: true,
            if_type: ARPHRD_CAN,
            speed_mbps: 0,
            mtu: 72,
            tx_queue_len: 1000,
            rx_bytes: 1024,
            tx_bytes: 2048,
            rx_packets: 128,
            tx_packets: 256,
            rx_errors: 1,
            tx_errors: 2,
            rx_dropped: 3,
            tx_dropped: 4,
            is_can: true,
            can_state: CAN_STATE_ERROR_ACTIVE,
            can_tx_errors: 5,
            can_rx_errors: 6,
            can_bus_off: 0,
        };
        let mut buf = [0u8; 256];
        let mut writer = Writer::new(&mut buf);
        sample.encode(&mut writer).expect("encode");
        let used = writer.len();
        let mut reader = Reader::new(&buf[..used]);
        let decoded = NetdevStats::decode(&mut reader).expect("decode");
        assert_eq!(decoded, sample);
    }
}
