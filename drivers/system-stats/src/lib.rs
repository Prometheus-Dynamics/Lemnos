//! Zero-allocation Linux `/proc` stats driver serving `system.stats/1`.
//!
//! Reads `/proc/stat`, `/proc/meminfo`, `/proc/loadavg`, and `/proc/uptime` using pre-opened file
//! handles and a fixed internal byte buffer so steady-state reads perform zero heap allocations.
//!
//! Settings from the device's `config` in the board file:
//!
//! - `proc_root` (string, optional): directory containing `stat`, `meminfo`, `loadavg`, and
//!   `uptime` (default `"/proc"`).

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use lemnos_contract_system_stats::{Stats, SystemStats as SystemStatsContract};
use lemnos_core::{
    Config, ConfigError, Description, Health, Item, Key, Kind, Lifecycle, MethodId, Result, Status,
    Unit, driver,
};

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

const DEFAULT_PROC_ROOT: &str = "/proc";
const BUF_LEN: usize = 4096;

const KEYS: &[Key] = &[Key::optional("proc_root", Kind::Str)];

/// Driver serving `system.stats/1` from `/proc/{stat,meminfo,loadavg,uptime}`.
#[driver("system-stats", provides = [SystemStatsContract])]
pub struct SystemStats {
    stat: File,
    meminfo: File,
    loadavg: File,
    uptime: File,
    buf: [u8; BUF_LEN],
    prev_cpu: Option<(u64, u64)>,
    location: String,
    read_failed: bool,
}

impl SystemStats {
    /// Opens `stat`, `meminfo`, `loadavg`, and `uptime` under `proc_root`.
    pub fn open(proc_root: &Path) -> Result<Self> {
        let stat = File::open(proc_root.join("stat")).map_err(|_| Status::NO_DEVICE)?;
        let meminfo = File::open(proc_root.join("meminfo")).map_err(|_| Status::NO_DEVICE)?;
        let loadavg = File::open(proc_root.join("loadavg")).map_err(|_| Status::NO_DEVICE)?;
        let uptime = File::open(proc_root.join("uptime")).map_err(|_| Status::NO_DEVICE)?;
        Ok(Self {
            stat,
            meminfo,
            loadavg,
            uptime,
            buf: [0; BUF_LEN],
            prev_cpu: None,
            location: proc_root.display().to_string(),
            read_failed: false,
        })
    }
}

impl Lifecycle for SystemStats {
    type Needs = SystemStatsNeeds;
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if cfg.str("proc_root").is_some_and(str::is_empty) {
            return Err(ConfigError::new("proc_root", "must not be empty"));
        }
        Ok(())
    }

    fn start(_needs: SystemStatsNeeds, cfg: &Config<'_>) -> Result<Self> {
        let root = cfg.str("proc_root").unwrap_or(DEFAULT_PROC_ROOT);
        if root.is_empty() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Self::open(Path::new(root))
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("proc stats read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, description: &mut Description) {
        description.set_location(&self.location);
        description.add(
            Item::value("cpu_busy", READ)
                .unit(Unit::One, -3)
                .field("cpu_busy_permille")
                .range(0, 1000)
                .step(1),
        );
        for name in [
            "cpu_user_ticks",
            "cpu_system_ticks",
            "cpu_idle_ticks",
            "cpu_iowait_ticks",
            "cpu_total_ticks",
            "mem_total_kib",
            "mem_available_kib",
            "mem_free_kib",
        ] {
            description.add(Item::value(name, READ).dimensionless().field(name).step(1));
        }
        for (item, field) in [
            ("load_1m", "load_1m_centi"),
            ("load_5m", "load_5m_centi"),
            ("load_15m", "load_15m_centi"),
        ] {
            description.add(
                Item::value(item, READ)
                    .unit(Unit::One, -2)
                    .field(field)
                    .step(1),
            );
        }
        description.add(
            Item::value("uptime_s", READ)
                .unit(Unit::Second, -3)
                .field("uptime_ms")
                .step(1),
        );
    }
}

impl SystemStatsContract for SystemStats {
    fn read(&mut self) -> Result<Stats> {
        match self.read_all() {
            Ok(stats) => {
                self.read_failed = false;
                Ok(stats)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

impl SystemStats {
    fn read_all(&mut self) -> Result<Stats> {
        let stat_len = read_into(&mut self.stat, &mut self.buf)?;
        let cpu = parse_proc_stat(&self.buf[..stat_len]).ok_or(Status::IO)?;

        let mem_len = read_into(&mut self.meminfo, &mut self.buf)?;
        let (mem_total_kib, mem_available_kib, mem_free_kib) =
            parse_proc_meminfo(&self.buf[..mem_len]).ok_or(Status::IO)?;

        let load_len = read_into(&mut self.loadavg, &mut self.buf)?;
        let (load_1m_centi, load_5m_centi, load_15m_centi) =
            parse_proc_loadavg(&self.buf[..load_len]).ok_or(Status::IO)?;

        let up_len = read_into(&mut self.uptime, &mut self.buf)?;
        let uptime_ms = parse_proc_uptime(&self.buf[..up_len]).ok_or(Status::IO)?;

        let idle_all = cpu.idle.saturating_add(cpu.iowait);
        let cpu_busy_permille = match self.prev_cpu {
            Some((prev_total, prev_idle)) => {
                let dt = cpu.total.saturating_sub(prev_total);
                let di = idle_all.saturating_sub(prev_idle);
                if dt > 0 {
                    let busy = dt.saturating_sub(di);
                    let permille = u128::from(busy) * 1000 / u128::from(dt);
                    u32::try_from(permille.min(1000)).unwrap_or(1000)
                } else {
                    0
                }
            }
            None => 0,
        };
        self.prev_cpu = Some((cpu.total, idle_all));

        Ok(Stats {
            cpu_busy_permille,
            cpu_user_ticks: cpu.user,
            cpu_system_ticks: cpu.system,
            cpu_idle_ticks: cpu.idle,
            cpu_iowait_ticks: cpu.iowait,
            cpu_total_ticks: cpu.total,
            mem_total_kib,
            mem_available_kib,
            mem_free_kib,
            load_1m_centi,
            load_5m_centi,
            load_15m_centi,
            uptime_ms,
        })
    }
}

/// Seeks `file` to byte 0 and reads fresh bytes into `buf` without allocating.
fn read_into(file: &mut File, buf: &mut [u8]) -> Result<usize> {
    file.seek(SeekFrom::Start(0)).map_err(|_| Status::IO)?;
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => return Err(Status::IO),
        }
    }
    Ok(total)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CpuTicks {
    user: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    total: u64,
}

/// Parses the aggregate `cpu ` line from `/proc/stat`.
fn parse_proc_stat(bytes: &[u8]) -> Option<CpuTicks> {
    let line = bytes
        .split(|&b| b == b'\n')
        .find(|l| l.starts_with(b"cpu "))?;
    let mut cols = [0u64; 10];
    let mut count = 0usize;
    let mut total = 0u64;
    for token in split_ascii_ws(&line[4..]) {
        let value = parse_u64(token)?;
        if let Some(slot) = cols.get_mut(count) {
            *slot = value;
        }
        count += 1;
        total = total.saturating_add(value);
    }
    if count < 4 {
        return None;
    }
    let user = cols[0].saturating_add(cols[1]);
    let system = cols[2]
        .saturating_add(cols[5])
        .saturating_add(cols[6])
        .saturating_add(cols[7]);
    let idle = cols[3];
    let iowait = cols[4];
    Some(CpuTicks {
        user,
        system,
        idle,
        iowait,
        total,
    })
}

/// Parses `MemTotal`, `MemAvailable`, and `MemFree` (KiB) from `/proc/meminfo`.
fn parse_proc_meminfo(bytes: &[u8]) -> Option<(u64, u64, u64)> {
    let mut total = None;
    let mut available = None;
    let mut free = None;
    for line in bytes.split(|&b| b == b'\n') {
        if let Some(rest) = line.strip_prefix(b"MemTotal:") {
            total = split_ascii_ws(rest).next().and_then(parse_u64);
        } else if let Some(rest) = line.strip_prefix(b"MemAvailable:") {
            available = split_ascii_ws(rest).next().and_then(parse_u64);
        } else if let Some(rest) = line.strip_prefix(b"MemFree:") {
            free = split_ascii_ws(rest).next().and_then(parse_u64);
        }
        if total.is_some() && available.is_some() && free.is_some() {
            break;
        }
    }
    Some((total?, available?, free?))
}

/// Parses 1m, 5m, and 15m load averages from `/proc/loadavg` in hundredths.
fn parse_proc_loadavg(bytes: &[u8]) -> Option<(u32, u32, u32)> {
    let mut tokens = split_ascii_ws(bytes);
    let m1 = parse_fixed_u64(tokens.next()?, 2).and_then(|v| u32::try_from(v).ok())?;
    let m5 = parse_fixed_u64(tokens.next()?, 2).and_then(|v| u32::try_from(v).ok())?;
    let m15 = parse_fixed_u64(tokens.next()?, 2).and_then(|v| u32::try_from(v).ok())?;
    Some((m1, m5, m15))
}

/// Parses the first field of `/proc/uptime` (seconds) into whole milliseconds.
fn parse_proc_uptime(bytes: &[u8]) -> Option<u64> {
    let token = split_ascii_ws(bytes).next()?;
    parse_fixed_u64(token, 3)
}

fn split_ascii_ws(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(u8::is_ascii_whitespace)
        .filter(|tok| !tok.is_empty())
}

fn parse_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(acc)
}

/// Parses an unsigned decimal with optional fractional part scaled by `10^decimals`.
fn parse_fixed_u64(bytes: &[u8], decimals: u32) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut parts = bytes.splitn(2, |&b| b == b'.');
    let whole_bytes = parts.next()?;
    let whole = parse_u64(whole_bytes)?;
    let scale = 10u64.checked_pow(decimals)?;
    let mut scaled = whole.checked_mul(scale)?;
    if let Some(frac_bytes) = parts.next() {
        if frac_bytes.is_empty() {
            return None;
        }
        let mut factor = scale;
        for &b in frac_bytes {
            if !b.is_ascii_digit() {
                return None;
            }
            if factor > 1 {
                factor /= 10;
                scaled = scaled.checked_add(u64::from(b - b'0').checked_mul(factor)?)?;
            }
        }
    }
    Some(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempProc(PathBuf);

    impl TempProc {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("lemnos-system-stats-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp proc dir");
            Self(dir)
        }

        fn write(&self, file: &str, content: &str) {
            std::fs::write(self.0.join(file), content).expect("write proc fixture");
        }
    }

    impl Drop for TempProc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn parses_proc_fixtures_and_computes_cpu_busy_delta() {
        let proc = TempProc::new("delta");
        proc.write(
            "stat",
            "cpu  100 20 50 800 30 5 5 0 0 0\ncpu0 50 10 25 400 15 2 3 0 0 0\n",
        );
        proc.write(
            "meminfo",
            "MemTotal:        4096000 kB\nMemFree:         1024000 kB\nMemAvailable:    3072000 kB\n",
        );
        proc.write("loadavg", "0.42 1.25 12.30 2/314 1923\n");
        proc.write("uptime", "1234.56 4800.12\n");

        let mut driver = SystemStats::open(&proc.0).expect("open");
        let first = driver.read().expect("first read");
        assert_eq!(driver.health(), Health::Ok);
        assert_eq!(first.cpu_busy_permille, 0);
        assert_eq!(first.cpu_user_ticks, 120);
        assert_eq!(first.cpu_system_ticks, 60);
        assert_eq!(first.cpu_idle_ticks, 800);
        assert_eq!(first.cpu_iowait_ticks, 30);
        assert_eq!(first.cpu_total_ticks, 1010);
        assert_eq!(first.mem_total_kib, 4_096_000);
        assert_eq!(first.mem_available_kib, 3_072_000);
        assert_eq!(first.mem_free_kib, 1_024_000);
        assert_eq!(first.load_1m_centi, 42);
        assert_eq!(first.load_5m_centi, 125);
        assert_eq!(first.load_15m_centi, 1230);
        assert_eq!(first.uptime_ms, 1_234_560);

        // Advance total by 200 ticks: +50 user, +25 system, +100 idle, +25 iowait => 75 busy / 200 = 375 permille.
        proc.write("stat", "cpu  150 20 75 900 55 5 5 0 0 0\n");
        let second = driver.read().expect("second read");
        assert_eq!(second.cpu_busy_permille, 375);
        assert_eq!(second.cpu_total_ticks, 1210);
    }

    #[test]
    fn malformed_proc_file_returns_io_and_degrades_until_recovered() {
        let proc = TempProc::new("malformed");
        proc.write("stat", "cpu  10 0 5 85 0 0 0 0\n");
        proc.write(
            "meminfo",
            "MemTotal: 100 kB\nMemFree: 50 kB\nMemAvailable: 75 kB\n",
        );
        proc.write("loadavg", "0.10 0.20 0.30 1/50 99\n");
        proc.write("uptime", "5.00 10.00\n");

        let mut driver = SystemStats::open(&proc.0).expect("open");
        assert!(driver.read().is_ok());

        proc.write("loadavg", "not-a-number\n");
        assert_eq!(driver.read(), Err(Status::IO));
        assert!(matches!(driver.health(), Health::Degraded(_)));

        proc.write("loadavg", "0.50 0.40 0.30 1/50 100\n");
        let recovered = driver.read().expect("recovered read");
        assert_eq!(recovered.load_1m_centi, 50);
        assert_eq!(driver.health(), Health::Ok);
    }

    #[test]
    fn missing_proc_root_returns_no_device() {
        let missing = PathBuf::from("/nonexistent-lemnos-system-stats-proc-dir");
        assert!(matches!(
            SystemStats::open(&missing),
            Err(Status::NO_DEVICE)
        ));
    }
}
