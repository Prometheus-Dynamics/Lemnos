//! The `system.stats/1` contract: host CPU, memory, load average, and uptime metrics.
//!
//! All values are carried as fixed-point integers so steady-state reads and encoding allocate
//! nothing and require no floating-point parsing.

#![no_std]

use lemnos_core::{Decode, Encode, Result, contract};

/// Host CPU, memory, load average, and uptime snapshot.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Aggregate CPU utilization since the previous read, in permille (`0..=1000`, i.e. 0.0 to
    /// 100.0 %). Zero on the first read or when total ticks have not advanced.
    pub cpu_busy_permille: u32,
    /// Cumulative user + nice CPU ticks from `/proc/stat`.
    pub cpu_user_ticks: u64,
    /// Cumulative system + irq + softirq + steal CPU ticks from `/proc/stat`.
    pub cpu_system_ticks: u64,
    /// Cumulative idle CPU ticks from `/proc/stat`.
    pub cpu_idle_ticks: u64,
    /// Cumulative I/O wait CPU ticks from `/proc/stat`.
    pub cpu_iowait_ticks: u64,
    /// Cumulative sum of all aggregate CPU tick counters from `/proc/stat`.
    pub cpu_total_ticks: u64,
    /// Total usable RAM in KiB (`MemTotal` from `/proc/meminfo`).
    pub mem_total_kib: u64,
    /// Available RAM in KiB (`MemAvailable` from `/proc/meminfo`).
    pub mem_available_kib: u64,
    /// Free RAM in KiB (`MemFree` from `/proc/meminfo`).
    pub mem_free_kib: u64,
    /// 1-minute load average in hundredths (e.g. `125` = `1.25`).
    pub load_1m_centi: u32,
    /// 5-minute load average in hundredths.
    pub load_5m_centi: u32,
    /// 15-minute load average in hundredths.
    pub load_15m_centi: u32,
    /// System uptime in milliseconds from `/proc/uptime`.
    pub uptime_ms: u64,
}

#[contract("system.stats", version = 1, kind = "system")]
pub trait SystemStats {
    /// Reads host CPU, memory, load average, and uptime counters.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<Stats>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{Reader, Writer};

    #[test]
    fn stats_round_trips_through_wire_codec() {
        let sample = Stats {
            cpu_busy_permille: 425,
            cpu_user_ticks: 1000,
            cpu_system_ticks: 250,
            cpu_idle_ticks: 8000,
            cpu_iowait_ticks: 50,
            cpu_total_ticks: 9300,
            mem_total_kib: 4_000_000,
            mem_available_kib: 3_100_000,
            mem_free_kib: 2_000_000,
            load_1m_centi: 125,
            load_5m_centi: 80,
            load_15m_centi: 42,
            uptime_ms: 98_765_430,
        };
        let mut buf = [0u8; 256];
        let mut writer = Writer::new(&mut buf);
        sample.encode(&mut writer).expect("encode");
        let used = writer.len();
        let mut reader = Reader::new(&buf[..used]);
        let decoded = Stats::decode(&mut reader).expect("decode");
        assert_eq!(decoded, sample);
    }
}
