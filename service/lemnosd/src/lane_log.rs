//! The lane log (`LEMNOSD_LANE_LOG=<file>`): every call and tick a device's lane runs or refuses,
//! as a fixed record, with how long it waited for the lane and how long it ran, and for a tick
//! when it was due. For a board run that needs each call's wait against its run time. Off unless
//! the variable names a file; a file in RAM (`/run`) keeps the flash out of it.
//!
//! The host hands each record to [`FileLaneLog::record`], which keeps it in a ring of fixed size
//! taken at start; a thread writes the ring to the file every [`FLUSH_EVERY`]. Nothing allocates
//! after start. A record that finds the ring full is counted, and the count goes in the file as a
//! record of its own kind. `<file>.devices` gets one `index id driver` line per device once the host
//! has started, so a reader can name them. Both files are made at start, before lemnosd gives up
//! root, so a directory only root may write to holds them.
//!
//! A record is [`RECORD_BYTES`] bytes, little-endian: `asked_ns` u64, `due_ns` u64, `waited_ns`
//! u64, `ran_ns` u64, `caller` u64, `device` u32, `status` i32, `method` u16, `contract` u8, `kind`
//! u8 (0 a tick, 1 a call, 2 records dropped: their count in `ran_ns`), then 4 bytes of zero.
//! Times are on the host's clock (CLOCK_MONOTONIC on a board).

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use lemnos_host::{DeviceInfo, LaneLog, LaneRecord};

pub const RECORD_BYTES: usize = 56;
/// The records kept between two writes.
const CAPACITY: usize = 16_384;
const FLUSH_EVERY: Duration = Duration::from_millis(200);

pub struct FileLaneLog {
    ring: Mutex<Vec<[u8; RECORD_BYTES]>>,
    dropped: AtomicU64,
}

impl LaneLog for FileLaneLog {
    fn record(&self, record: &LaneRecord) {
        let mut ring = self.ring.lock().unwrap_or_else(PoisonError::into_inner);
        if ring.len() < CAPACITY {
            ring.push(encode(record));
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// One record's bytes.
#[must_use]
pub fn encode(record: &LaneRecord) -> [u8; RECORD_BYTES] {
    let (kind, method, caller) = match record.call {
        Some((method, caller)) => (1u8, method, caller.0),
        None => (
            0,
            lemnos_core::MethodId {
                contract: 0,
                method: 0,
            },
            0,
        ),
    };
    let mut out = [0u8; RECORD_BYTES];
    out[0..8].copy_from_slice(&record.asked_ns.to_le_bytes());
    out[8..16].copy_from_slice(&record.due_ns.to_le_bytes());
    out[16..24].copy_from_slice(&record.waited_ns.to_le_bytes());
    out[24..32].copy_from_slice(&record.ran_ns.to_le_bytes());
    out[32..40].copy_from_slice(&caller.to_le_bytes());
    out[40..44].copy_from_slice(&record.device.to_le_bytes());
    out[44..48].copy_from_slice(&record.status.0.to_le_bytes());
    out[48..50].copy_from_slice(&method.method.to_le_bytes());
    out[50] = method.contract;
    out[51] = kind;
    out
}

fn dropped_record(count: u64) -> [u8; RECORD_BYTES] {
    let mut out = [0u8; RECORD_BYTES];
    out[24..32].copy_from_slice(&count.to_le_bytes());
    out[51] = 2;
    out
}

/// Makes `path` and `<path>.devices` anew and starts the thread that writes the records to the
/// first. The second is returned, for [`write_devices`].
///
/// # Errors
///
/// A file can't be made, or the thread can't be started.
pub fn start(path: &Path) -> io::Result<(Arc<FileLaneLog>, File)> {
    let file = File::create(path)?;
    let mut name = path.as_os_str().to_owned();
    name.push(".devices");
    let devices = File::create(name)?;
    let log = Arc::new(FileLaneLog {
        ring: Mutex::new(Vec::with_capacity(CAPACITY)),
        dropped: AtomicU64::new(0),
    });
    let writer = Arc::clone(&log);
    std::thread::Builder::new()
        .name("lemnos-lane-log".to_string())
        .spawn(move || write_on(&writer, file))?;
    Ok((log, devices))
}

fn write_on(log: &FileLaneLog, mut file: File) {
    let mut taken: Vec<[u8; RECORD_BYTES]> = Vec::with_capacity(CAPACITY);
    let mut bytes: Vec<u8> = Vec::with_capacity((CAPACITY + 1) * RECORD_BYTES);
    loop {
        std::thread::sleep(FLUSH_EVERY);
        std::mem::swap(
            &mut *log.ring.lock().unwrap_or_else(PoisonError::into_inner),
            &mut taken,
        );
        bytes.clear();
        for record in &taken {
            bytes.extend_from_slice(record);
        }
        taken.clear();
        let dropped = log.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            bytes.extend_from_slice(&dropped_record(dropped));
        }
        if !bytes.is_empty() && file.write_all(&bytes).is_err() {
            // A log that can't be written is not the daemon's failure: it stops writing.
            lemnos_linux_sys::stderr::log(
                crate::LogLevel::Warn,
                "lemnosd: the lane log can't be written: it stops here",
            );
            return;
        }
    }
}

/// Writes `index id driver`, a line per device, to the devices file [`start`] made.
///
/// # Errors
///
/// The file can't be written.
pub fn write_devices(mut file: File, devices: &[DeviceInfo]) -> io::Result<()> {
    let mut text = String::new();
    for device in devices {
        text.push_str(&format!(
            "{} {} {}\n",
            device.index, device.id, device.driver
        ));
    }
    file.write_all(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::{CallerId, MethodId, Status};

    #[test]
    fn records_reach_the_file_in_order_with_their_fields() {
        let dir = std::env::temp_dir().join(format!("lane-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lanes.bin");
        let (log, _) = start(&path).unwrap();
        let call = LaneRecord {
            device: 3,
            call: Some((
                MethodId {
                    contract: 1,
                    method: 15,
                },
                CallerId(7),
            )),
            asked_ns: 1_000,
            due_ns: 0,
            waited_ns: 250,
            ran_ns: 90,
            status: Status::BUSY,
        };
        let tick = LaneRecord {
            call: None,
            due_ns: 900,
            status: Status::OK,
            ..call
        };
        log.record(&call);
        log.record(&tick);
        std::thread::sleep(FLUSH_EVERY * 3);
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(bytes.len(), 2 * RECORD_BYTES);
        let u64_at = |r: &[u8], at: usize| u64::from_le_bytes(r[at..at + 8].try_into().unwrap());
        let (first, second) = bytes.split_at(RECORD_BYTES);
        assert_eq!(
            (
                u64_at(first, 0),
                u64_at(first, 16),
                u64_at(first, 24),
                u64_at(first, 32)
            ),
            (1_000, 250, 90, 7)
        );
        assert_eq!(u32::from_le_bytes(first[40..44].try_into().unwrap()), 3);
        assert_eq!(
            i32::from_le_bytes(first[44..48].try_into().unwrap()),
            Status::BUSY.0
        );
        assert_eq!((first[48], first[49], first[50], first[51]), (15, 0, 1, 1));
        assert_eq!((u64_at(second, 8), second[51]), (900, 0));
    }
}
