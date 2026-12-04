//! Zero-allocation Linux filesystem and block device telemetry driver serving `system.storage/1`.
//!
//! Queries filesystem capacity, inodes, and read-only status via `fstatvfs` on a pre-opened mount
//! directory descriptor, and optionally reads cumulative read/write sector counts from
//! `/sys/block/<device>/stat` plus eMMC `life_time` and `pre_eol_info` when present.
//!
//! Settings from the device's `config` in the board file:
//!
//! - `path` (string, required): mounted directory to inspect, for example `"/"` or `"/data"`.
//! - `block_device` (string, optional): block device name under `sys_block`, for example
//!   `"mmcblk0"` or `"nvme0n1"`.
//! - `sys_block` (string, optional): sysfs block tree root (default `"/sys/block"`).
//! - `warn_used_permille` (integer, optional): warning threshold in permille (`0..=1000`).

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::fd::AsFd;
use std::path::Path;

use lemnos_contract_system_storage::{StorageStats, SystemStorage};
use lemnos_core::{
    Config, ConfigError, Description, Health, HostOwned, Item, Key, Kind, Lifecycle, MethodId,
    Reading, RefusalKind, Result, Status, Unit, driver,
};
use lemnos_linux_sys::statfs;

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

const DEFAULT_SYS_BLOCK: &str = "/sys/block";
const BUF_LEN: usize = 512;

const KEYS: &[Key] = &[
    Key::required("path", Kind::Str),
    Key::optional("block_device", Kind::Str),
    Key::optional("sys_block", Kind::Str),
    Key::optional("warn_used_permille", Kind::Int),
];

/// Linux filesystem and block telemetry driver serving `system.storage/1`.
#[driver("linux-storage", provides = [SystemStorage])]
pub struct LinuxStorage {
    mount_dir: File,
    block_stat: Option<File>,
    life_time: Option<File>,
    pre_eol_info: Option<File>,
    buf: [u8; BUF_LEN],
    location: String,
    warn_used_permille: Option<i64>,
    read_failed: bool,
}

impl LinuxStorage {
    /// Opens a mount path and optional block sysfs files directly for tests and allocation proofs.
    pub fn open(mount_path: &Path, block_device: Option<&str>, sys_block: &Path) -> Result<Self> {
        let mount_dir = File::open(mount_path).map_err(|_| Status::NO_DEVICE)?;
        let (block_stat, life_time, pre_eol_info) = match block_device {
            Some(dev) => {
                let dev_dir = sys_block.join(dev);
                let stat = File::open(dev_dir.join("stat")).map_err(|_| Status::NO_DEVICE)?;
                let life = File::open(dev_dir.join("device/life_time")).ok();
                let eol = File::open(dev_dir.join("device/pre_eol_info")).ok();
                (Some(stat), life, eol)
            }
            None => (None, None, None),
        };
        Ok(Self {
            mount_dir,
            block_stat,
            life_time,
            pre_eol_info,
            buf: [0; BUF_LEN],
            location: mount_path.display().to_string(),
            warn_used_permille: None,
            read_failed: false,
        })
    }

    fn read_inner(&mut self) -> Result<StorageStats> {
        let fs = statfs::fstatvfs(self.mount_dir.as_fd()).map_err(|_| Status::IO)?;
        let total_kib = fs.total_bytes / 1024;
        let available_kib = fs.available_bytes / 1024;
        let free_kib = fs.free_bytes / 1024;
        let used_kib = total_kib.saturating_sub(free_kib);
        let used_permille = used_kib
            .saturating_mul(1000)
            .checked_div(total_kib)
            .map_or(0, |v| u32::try_from(v).unwrap_or(1000).min(1000));

        let (read_sectors, write_sectors) = match self.block_stat.as_mut() {
            Some(file) => {
                let text = read_into(file, &mut self.buf)?;
                parse_block_stat(text)?
            }
            None => (0, 0),
        };

        let (life_time_a, life_time_b) = match self.life_time.as_mut() {
            Some(file) => read_into(file, &mut self.buf)
                .ok()
                .and_then(parse_life_time)
                .unwrap_or((0, 0)),
            None => (0, 0),
        };

        let pre_eol_info = match self.pre_eol_info.as_mut() {
            Some(file) => read_into(file, &mut self.buf)
                .ok()
                .and_then(parse_hex_u8)
                .unwrap_or(0),
            None => 0,
        };

        Ok(StorageStats {
            total_kib,
            available_kib,
            used_kib,
            used_permille,
            inodes_total: fs.inodes_total,
            inodes_free: fs.inodes_free,
            readonly: fs.readonly,
            read_sectors,
            write_sectors,
            life_time_a,
            life_time_b,
            pre_eol_info,
        })
    }
}

impl Lifecycle for LinuxStorage {
    type Needs = LinuxStorageNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if cfg.str("path").is_none_or(str::is_empty) {
            return Err(ConfigError::new("path", "must not be empty"));
        }
        if let Some(dev) = cfg.str("block_device")
            && (dev.is_empty() || dev.contains('/') || dev == "." || dev == "..")
        {
            return Err(ConfigError::new(
                "block_device",
                "must be a plain block device name",
            ));
        }
        if cfg.str("sys_block").is_some_and(str::is_empty) {
            return Err(ConfigError::new("sys_block", "must not be empty"));
        }
        if let Some(warn) = cfg.int("warn_used_permille")
            && !(0..=1000).contains(&warn)
        {
            return Err(ConfigError::new(
                "warn_used_permille",
                "must be between 0 and 1000",
            ));
        }
        Ok(())
    }

    fn start(_needs: LinuxStorageNeeds, cfg: &Config<'_>) -> Result<Self> {
        let path_str = cfg.str("path").ok_or(Status::INVALID_ARGUMENT)?;
        let mount_path = Path::new(path_str);
        let mount_dir = File::open(mount_path).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                cfg.refuse(
                    Status::NO_DEVICE,
                    RefusalKind::Absent,
                    format_args!("no mount path at {path_str}"),
                )
            } else {
                cfg.refuse(
                    Status::IO,
                    RefusalKind::Failed,
                    format_args!("cannot open mount path {path_str}"),
                )
            }
        })?;

        let sys_block = Path::new(cfg.str("sys_block").unwrap_or(DEFAULT_SYS_BLOCK));
        let (block_stat, life_time, pre_eol_info) = match cfg.str("block_device") {
            Some(dev) => {
                let dev_dir = sys_block.join(dev);
                let stat_path = dev_dir.join("stat");
                let stat = File::open(&stat_path).map_err(|err| {
                    if err.kind() == io::ErrorKind::NotFound {
                        cfg.refuse(
                            Status::NO_DEVICE,
                            RefusalKind::Absent,
                            format_args!("no block stat at {}", stat_path.display()),
                        )
                    } else {
                        cfg.refuse(
                            Status::IO,
                            RefusalKind::Failed,
                            format_args!("cannot open {}", stat_path.display()),
                        )
                    }
                })?;
                let life = File::open(dev_dir.join("device/life_time")).ok();
                let eol = File::open(dev_dir.join("device/pre_eol_info")).ok();
                (Some(stat), life, eol)
            }
            None => (None, None, None),
        };

        Ok(Self {
            mount_dir,
            block_stat,
            life_time,
            pre_eol_info,
            buf: [0; BUF_LEN],
            location: path_str.to_string(),
            warn_used_permille: cfg.int("warn_used_permille"),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("storage stats read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        let mut used = Item::value("used_ratio", READ)
            .unit(Unit::One, -3)
            .field("used_permille")
            .range(0, 1000)
            .step(1);
        if let Some(warn) = self.warn_used_permille {
            used = used.warn_above(warn);
        }
        out.add(used);
        for name in [
            "total_kib",
            "available_kib",
            "used_kib",
            "inodes_total",
            "inodes_free",
            "read_sectors",
            "write_sectors",
            "life_time_a",
            "life_time_b",
            "pre_eol_info",
        ] {
            out.add(Item::value(name, READ).dimensionless().field(name).step(1));
        }
        out.add(
            Item::value("readonly", READ)
                .dimensionless()
                .field("readonly")
                .reading(Reading::Switch),
        );
    }
}

impl SystemStorage for LinuxStorage {
    fn read(&mut self) -> Result<StorageStats> {
        match self.read_inner() {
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

fn read_into<'a>(file: &mut File, buf: &'a mut [u8; BUF_LEN]) -> Result<&'a str> {
    file.seek(SeekFrom::Start(0)).map_err(|_| Status::IO)?;
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Status::IO),
        }
    }
    if total == 0 || total == buf.len() {
        return Err(Status::IO);
    }
    core::str::from_utf8(&buf[..total]).map_err(|_| Status::IO)
}

/// Parses Linux `/sys/block/<dev>/stat` (fields 2 = read_sectors, 6 = write_sectors, 0-indexed).
fn parse_block_stat(text: &str) -> Result<(u64, u64)> {
    let mut fields = text.split_ascii_whitespace();
    let _rd_ios = fields.next().ok_or(Status::IO)?;
    let _rd_merges = fields.next().ok_or(Status::IO)?;
    let rd_sectors = fields
        .next()
        .ok_or(Status::IO)?
        .parse::<u64>()
        .map_err(|_| Status::IO)?;
    let _rd_ticks = fields.next().ok_or(Status::IO)?;
    let _wr_ios = fields.next().ok_or(Status::IO)?;
    let _wr_merges = fields.next().ok_or(Status::IO)?;
    let wr_sectors = fields
        .next()
        .ok_or(Status::IO)?
        .parse::<u64>()
        .map_err(|_| Status::IO)?;
    Ok((rd_sectors, wr_sectors))
}

fn parse_hex_u8(text: &str) -> Option<u8> {
    let token = text.trim();
    let hex = token
        .strip_prefix("0x")
        .or_else(|| token.strip_prefix("0X"))
        .unwrap_or(token);
    u8::from_str_radix(hex, 16).ok()
}

fn parse_life_time(text: &str) -> Option<(u8, u8)> {
    let mut parts = text.split_ascii_whitespace();
    let a = parse_hex_u8(parts.next()?)?;
    let b = parse_hex_u8(parts.next()?)?;
    Some((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct TempTree(PathBuf);

    impl TempTree {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lemnos-linux-storage-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_mount_space_block_sectors_and_emmc_wear() {
        let tree = TempTree::new("full");
        let block = tree.0.join("sys_block/mmcblk0/device");
        fs::create_dir_all(&block).unwrap();
        fs::write(
            tree.0.join("sys_block/mmcblk0/stat"),
            "  120  5  4096  80  300  12  8192  150  0  110  230\n",
        )
        .unwrap();
        fs::write(block.join("life_time"), "0x01 0x02\n").unwrap();
        fs::write(block.join("pre_eol_info"), "0x01\n").unwrap();

        let mount = tree.0.to_str().unwrap();
        let sys_block = tree.0.join("sys_block");
        let sys_block_str = sys_block.to_str().unwrap();
        let entries = [
            ("path", ConfigValue::Str(mount)),
            ("block_device", ConfigValue::Str("mmcblk0")),
            ("sys_block", ConfigValue::Str(sys_block_str)),
            ("warn_used_permille", ConfigValue::Int(900)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        LinuxStorage::check_config(&cfg).unwrap();
        let mut drv = LinuxStorage::start(LinuxStorageNeeds {}, &cfg).unwrap();
        let stats = drv.read().unwrap();
        assert!(stats.total_kib > 0);
        assert!(stats.total_kib >= stats.available_kib);
        assert!(stats.used_permille <= 1000);
        assert_eq!(stats.read_sectors, 4096);
        assert_eq!(stats.write_sectors, 8192);
        assert_eq!(stats.life_time_a, 1);
        assert_eq!(stats.life_time_b, 2);
        assert_eq!(stats.pre_eol_info, 1);
        assert!(matches!(drv.health(), Health::Ok));
    }

    #[test]
    fn works_without_block_device_and_rejects_bad_config() {
        let tree = TempTree::new("mount-only");
        let mount = tree.0.to_str().unwrap();
        let entries = [("path", ConfigValue::Str(mount))];
        let cfg = Config::new(&entries).for_host_owned();
        LinuxStorage::check_config(&cfg).unwrap();
        let mut drv = LinuxStorage::start(LinuxStorageNeeds {}, &cfg).unwrap();
        let stats = drv.read().unwrap();
        assert!(stats.total_kib > 0);
        assert_eq!(stats.read_sectors, 0);
        assert_eq!(stats.write_sectors, 0);
        assert_eq!(stats.life_time_a, 0);

        let bad_dev = [
            ("path", ConfigValue::Str(mount)),
            ("block_device", ConfigValue::Str("../etc")),
        ];
        assert!(LinuxStorage::check_config(&Config::new(&bad_dev)).is_err());

        let bad_warn = [
            ("path", ConfigValue::Str(mount)),
            ("warn_used_permille", ConfigValue::Int(1001)),
        ];
        assert!(LinuxStorage::check_config(&Config::new(&bad_warn)).is_err());
    }
}
