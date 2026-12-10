//! Stall records (`LEMNOSD_DIAGNOSTICS=<dir>`): when a stream stalls, one text file in `<dir>` that
//! says what lemnosd saw at that moment, so a stall on a board can be read afterwards without anyone
//! having been there. Off unless the variable names a directory.
//!
//! The host tells of each stall as it makes the edge ([`lemnos_host::StallLog`]): a new stall, or a
//! standing one that changes between the driver's own failure and its consumer's hold. The event is
//! handed to a thread of its own over a bounded channel (nothing allocates on the host's side; an
//! event that finds the channel full is counted, and the count goes in the next record). That thread
//! writes the record:
//!
//! - when, on the wall clock and on the host's clock, the stalled device, the stall's start, whose
//!   stall it is (the driver's own, retrying, or its consumer's hold) and the device's reason;
//! - every device: its state, health and reason with the figures for it, and what the host knows of
//!   its driver now (whether a tick is running, posted or hung, when the next is due, and the
//!   driver's own figures for a record: `Driver::diagnostics`);
//! - lemnosd's threads, each with its state and what it waits in (`/proc/self/task`);
//! - with the lane log on (`LEMNOSD_LANE_LOG`), every call and tick of the last two seconds.
//!
//! The directory is kept to [`LIMIT_BYTES`]: after each record, the oldest records go until the
//! rest fit. A record is named `stall-<UTC time>-<device>.txt`, so the oldest sorts first. The
//! directory is made at start, while lemnosd is root; lemnosd keeps uid 0, so it may write there
//! after it gives up its other privileges.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{SystemTime, UNIX_EPOCH};

use lemnos_core::{Figures, Health};
use lemnos_host::{Host, StallEvent, StallLog};

use crate::lane_log::RECORD_BYTES;

/// The most the directory's records may take together.
pub const LIMIT_BYTES: u64 = 8 * 1024 * 1024;
/// Events waiting for the writer; one past this is counted, not kept.
const QUEUE: usize = 16;
/// How far back a record reads the lane log.
const LANE_BACK_NS: u64 = 2_000_000_000;
/// The lane log's tail read for a record: as many records as the log keeps between two writes.
const LANE_TAIL_RECORDS: u64 = 16_384;

/// The host's end: hands each stall on to the writer.
pub struct Records {
    events: SyncSender<StallEvent>,
    dropped: Arc<AtomicU64>,
}

impl StallLog for Records {
    fn stalled(&self, event: StallEvent) {
        if let Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) =
            self.events.try_send(event)
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// The writer's end, for [`run`].
pub struct Writer {
    dir: PathBuf,
    lane_log: Option<PathBuf>,
    events: Receiver<StallEvent>,
    dropped: Arc<AtomicU64>,
}

/// Makes `dir` (and its parents) and both ends. Called while lemnosd is root.
///
/// # Errors
/// The directory can't be made.
pub fn start(dir: &Path, lane_log: Option<&Path>) -> io::Result<(Arc<Records>, Writer)> {
    fs::create_dir_all(dir)?;
    let (events, received) = sync_channel(QUEUE);
    let dropped = Arc::new(AtomicU64::new(0));
    Ok((
        Arc::new(Records {
            events,
            dropped: Arc::clone(&dropped),
        }),
        Writer {
            dir: dir.to_path_buf(),
            lane_log: lane_log.map(Path::to_path_buf),
            events: received,
            dropped,
        },
    ))
}

/// How long a record waits for the stalled device's driver to come out of the tick or call that made
/// the edge, so its figures and status can be read. A driver still in it after this (a hung tick)
/// is recorded as it is: "in a call or tick, not read".
const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

/// Waits, up to [`SETTLE`], until `device`'s driver can be read: the edge is made inside the tick or
/// call that saw the stall, and the host stores the device's status as that ends.
fn settle(host: &Host, device: u32) {
    let until = std::time::Instant::now() + SETTLE;
    while host
        .diagnose(device)
        .is_some_and(|diagnosis| diagnosis.figures.is_none())
        && std::time::Instant::now() < until
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Writes a record for each stall until `stopping` says so (looked at every half second) or the
/// host's end is gone. A record that can't be written is said on standard error and the next is
/// tried.
pub fn run(writer: &Writer, host: &Host, stopping: &dyn Fn() -> bool) {
    while !stopping() {
        let event = match writer
            .events
            .recv_timeout(std::time::Duration::from_millis(500))
        {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        };
        settle(host, event.device);
        let dropped = writer.dropped.swap(0, Ordering::Relaxed);
        let now = host.clock_ns();
        let text = record(host, &event, now, dropped, writer.lane_log.as_deref());
        let name = file_name(SystemTime::now(), host, event.device);
        let written = fs::write(writer.dir.join(&name), text.as_bytes())
            .and_then(|()| prune(&writer.dir, LIMIT_BYTES));
        if let Err(error) = written {
            lemnos_linux_sys::stderr::log(
                crate::LogLevel::Warn,
                &format!(
                    "lemnosd: the stall record {name} can't be written in {}: {error}",
                    writer.dir.display()
                ),
            );
        }
    }
}

/// `stall-<UTC>-<device>.txt`, the time to the millisecond, so names sort oldest first.
fn file_name(at: SystemTime, host: &Host, device: u32) -> String {
    let id = host
        .devices()
        .into_iter()
        .find(|info| info.index == device)
        .map_or_else(|| format!("device{device}"), |info| info.id);
    let id: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("stall-{}-{id}.txt", utc(at, true))
}

/// The record's text. `now_ns` is the host's clock as it is written.
#[must_use]
pub fn record(
    host: &Host,
    event: &StallEvent,
    now_ns: u64,
    dropped: u64,
    lane_log: Option<&Path>,
) -> String {
    let devices = host.devices();
    let mut out = String::new();
    let _ = writeln!(out, "lemnosd stall record");
    let _ = writeln!(out, "written: {} UTC", utc(SystemTime::now(), false));
    let _ = writeln!(out, "clock_ns: {now_ns}");
    let stalled = devices.iter().find(|info| info.index == event.device);
    let _ = writeln!(
        out,
        "device: {} (index {})",
        stalled.map_or("?", |info| info.id.as_str()),
        event.device
    );
    let _ = writeln!(
        out,
        "since_ns: {} ({} ms before this record)",
        event.since_ns,
        now_ns.saturating_sub(event.since_ns) / 1_000_000
    );
    let _ = writeln!(
        out,
        "whose: {}",
        if event.held {
            "the consumer's: it holds every buffer the device needs (the stream reads held)"
        } else {
            "the device's own: it is failing or being retried (the stream reads retrying)"
        }
    );
    let _ = writeln!(out, "reason: {}", event.reason);
    if dropped > 0 {
        let _ = writeln!(
            out,
            "stalls not recorded before this one (the writer was behind): {dropped}"
        );
    }
    let _ = writeln!(out, "\ndevices:");
    for info in &devices {
        let _ = write!(
            out,
            "  {} [{}] driver {} link {}: {:?}, {}",
            info.id,
            info.index,
            info.driver,
            info.link.as_deref().unwrap_or("-"),
            info.state,
            health_text(info.health)
        );
        if !info.figures.is_empty() {
            let _ = write!(out, " ({})", figures_text(&info.figures));
        }
        let _ = writeln!(out);
        if let Some(diagnosis) = host.diagnose(info.index) {
            let _ = write!(
                out,
                "      tick: running {}, posted {}, hung {}, next {}",
                u8::from(diagnosis.in_tick),
                u8::from(diagnosis.posted),
                u8::from(diagnosis.hung),
                if diagnosis.next_tick_ns == u64::MAX {
                    "none".to_string()
                } else {
                    format!(
                        "in {} ms",
                        i128::from(diagnosis.next_tick_ns) / 1_000_000
                            - i128::from(now_ns) / 1_000_000
                    )
                }
            );
            match diagnosis.figures {
                Some(figures) if !figures.is_empty() => {
                    let _ = write!(out, "; driver: {}", figures_text(&figures));
                }
                Some(_) => {}
                None => {
                    let _ = write!(out, "; driver: in a call or tick, not read");
                }
            }
            let _ = writeln!(out);
        }
    }
    let _ = writeln!(out, "\nthreads:");
    threads(&mut out);
    if let Some(path) = lane_log {
        let _ = writeln!(
            out,
            "\nlane log, the last {} ms (asked_ns device kind method caller waited_us ran_us status):",
            LANE_BACK_NS / 1_000_000
        );
        if let Err(error) = lane_tail(&mut out, path, now_ns, &devices) {
            let _ = writeln!(out, "  not read: {error}");
        }
    }
    out
}

fn health_text(health: Health) -> String {
    match health {
        Health::Ok => "ok".to_string(),
        Health::Degraded(why) => format!("degraded: {why}"),
        Health::Failed(why) => format!("failed: {why}"),
        Health::Gone(why) => format!("gone: {why}"),
        Health::Held(why) => format!("held: {why}"),
    }
}

fn figures_text(figures: &Figures) -> String {
    let mut out = String::new();
    for (at, (name, value)) in figures.iter().enumerate() {
        if at > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{name} {value}");
    }
    out
}

/// Each of lemnosd's threads: its id, name, state, and the kernel function it waits in.
fn threads(out: &mut String) {
    let Ok(tasks) = fs::read_dir("/proc/self/task") else {
        let _ = writeln!(out, "  /proc/self/task can't be read");
        return;
    };
    let mut lines = Vec::new();
    for task in tasks.flatten() {
        let path = task.path();
        let stat = fs::read_to_string(path.join("stat")).unwrap_or_default();
        let wchan = fs::read_to_string(path.join("wchan")).unwrap_or_default();
        let (name, state) = match (stat.find('('), stat.rfind(')')) {
            (Some(open), Some(close)) if open < close => (
                &stat[open + 1..close],
                stat[close + 1..].split_whitespace().next().unwrap_or("?"),
            ),
            _ => ("?", "?"),
        };
        lines.push(format!(
            "  {} {name} {state} {}",
            task.file_name().to_string_lossy(),
            if wchan.is_empty() || wchan == "0" {
                "-"
            } else {
                wchan.trim()
            }
        ));
    }
    lines.sort();
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

/// The lane log's records of the last [`LANE_BACK_NS`], read from the file's tail.
fn lane_tail(
    out: &mut String,
    path: &Path,
    now_ns: u64,
    devices: &[lemnos_host::DeviceInfo],
) -> io::Result<()> {
    let mut file = fs::File::open(path)?;
    let size = file.metadata()?.len();
    let whole = size - size % RECORD_BYTES as u64;
    let take = whole.min(LANE_TAIL_RECORDS * RECORD_BYTES as u64);
    file.seek(SeekFrom::Start(whole - take))?;
    let mut bytes = vec![0u8; usize::try_from(take).unwrap_or(0)];
    file.read_exact(&mut bytes)?;
    let from = now_ns.saturating_sub(LANE_BACK_NS);
    let mut rows: Vec<[u8; RECORD_BYTES]> = bytes
        .as_chunks::<RECORD_BYTES>()
        .0
        .iter()
        .filter(|record| u64_at(record, 0) >= from)
        .copied()
        .collect();
    rows.sort_by_key(|record| u64_at(record, 0));
    for record in rows {
        let device = u32::from_le_bytes([record[40], record[41], record[42], record[43]]);
        let name = devices
            .iter()
            .find(|info| info.index == device)
            .map_or("?", |info| info.id.as_str());
        let kind = match record[51] {
            0 => "tick",
            1 => "call",
            _ => "dropped",
        };
        let status = i32::from_le_bytes([record[44], record[45], record[46], record[47]]);
        let _ = writeln!(
            out,
            "  {} {name} {kind} {}.{} {} {} {} {status}",
            u64_at(&record, 0),
            record[50],
            u16::from_le_bytes([record[48], record[49]]),
            u64_at(&record, 32),
            u64_at(&record, 16) / 1_000,
            u64_at(&record, 24) / 1_000,
        );
    }
    Ok(())
}

fn u64_at(record: &[u8; RECORD_BYTES], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&record[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Removes the oldest `stall-*.txt` in `dir` until the rest take at most `limit` bytes.
///
/// # Errors
/// The directory can't be read, or a record can't be removed.
pub fn prune(dir: &Path, limit: u64) -> io::Result<()> {
    let mut records: Vec<(String, u64)> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let is_record = name.starts_with("stall-")
                && Path::new(&name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"));
            let size = entry.metadata().ok()?.len();
            is_record.then_some((name, size))
        })
        .collect();
    records.sort();
    let mut total: u64 = records.iter().map(|(_, size)| size).sum();
    for (name, size) in records {
        if total <= limit {
            break;
        }
        fs::remove_file(dir.join(&name))?;
        total -= size;
    }
    Ok(())
}

/// `at` as UTC: `2026-12-10T05:54:58.751` (with `compact`, `20261210T055458.751Z`, for a name).
fn utc(at: SystemTime, compact: bool) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let millis = since.subsec_millis();
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rest = secs % 86_400;
    let (hour, minute, second) = (rest / 3_600, rest % 3_600 / 60, rest % 60);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    if compact {
        format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}.{millis:03}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn utc_names_the_day_and_time() {
        let at = UNIX_EPOCH + Duration::from_millis(1_796_882_098_751);
        assert_eq!(utc(at, false), "2026-12-10T05:54:58.751");
        assert_eq!(utc(at, true), "20261210T055458.751Z");
        assert_eq!(utc(UNIX_EPOCH, false), "1970-01-01T00:00:00.000");
    }

    /// The oldest records go first until the rest fit, and other files are left alone. Fails
    /// without the prune: every record stayed.
    #[test]
    fn prune_drops_the_oldest_records_until_the_rest_fit() {
        let dir = std::env::temp_dir().join(format!("lemnosd-stall-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (name, size) in [
            ("stall-20261210T050000.000Z-a.txt", 400),
            ("stall-20261210T050001.000Z-b.txt", 400),
            ("stall-20261210T050002.000Z-c.txt", 400),
            ("other.txt", 5_000),
        ] {
            fs::write(dir.join(name), vec![b'x'; size]).unwrap();
        }
        prune(&dir, 900).unwrap();
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "other.txt",
                "stall-20261210T050001.000Z-b.txt",
                "stall-20261210T050002.000Z-c.txt"
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
