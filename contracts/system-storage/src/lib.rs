//! The `system.storage/1` contract: mounted filesystem capacity, inodes, block I/O, and media wear.
//!
//! All values are carried as fixed-point integers or flags so steady-state reads and encoding
//! allocate nothing.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::{Decode, Encode, Result, contract};

/// Filesystem and optional backing block device telemetry snapshot.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StorageStats {
    /// Total filesystem capacity in KiB.
    pub total_kib: u64,
    /// Available capacity for unprivileged writers in KiB.
    pub available_kib: u64,
    /// Used capacity (`total_kib - free_kib`) in KiB.
    pub used_kib: u64,
    /// Used capacity share in permille (`0..=1000`).
    pub used_permille: u32,
    /// Total inode count on the filesystem.
    pub inodes_total: u64,
    /// Free inodes available to unprivileged writers.
    pub inodes_free: u64,
    /// True when the mount is read-only (`ST_RDONLY`).
    pub readonly: bool,
    /// Cumulative sectors read from `/sys/block/<dev>/stat` (0 when no block device is configured).
    pub read_sectors: u64,
    /// Cumulative sectors written to `/sys/block/<dev>/stat` (0 when no block device is configured).
    pub write_sectors: u64,
    /// eMMC type-A life time estimate (`0x01`..=`0x0b`, 0 when absent).
    pub life_time_a: u8,
    /// eMMC type-B life time estimate (`0x01`..=`0x0b`, 0 when absent).
    pub life_time_b: u8,
    /// eMMC pre-EOL status (`1` normal, `2` warning, `3` urgent, 0 when absent).
    pub pre_eol_info: u8,
}

#[contract("system.storage", version = 1, kind = "system")]
pub trait SystemStorage {
    /// Reads mounted filesystem capacity, inodes, block I/O, and optional media wear.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<StorageStats>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{Reader, Writer};

    #[test]
    fn storage_stats_round_trips_through_wire_codec() {
        let sample = StorageStats {
            total_kib: 30_000_000,
            available_kib: 25_000_000,
            used_kib: 5_000_000,
            used_permille: 166,
            inodes_total: 1_900_000,
            inodes_free: 1_850_000,
            readonly: false,
            read_sectors: 123_456,
            write_sectors: 654_321,
            life_time_a: 1,
            life_time_b: 2,
            pre_eol_info: 1,
        };
        let mut buf = [0u8; 256];
        let mut writer = Writer::new(&mut buf);
        sample.encode(&mut writer).expect("encode");
        let used = writer.len();
        let mut reader = Reader::new(&buf[..used]);
        let decoded = StorageStats::decode(&mut reader).expect("decode");
        assert_eq!(decoded, sample);
    }
}
