//! Zero-allocation Linux `/sys/bus/usb/devices` summary driver serving `system.usb/1`.
//!
//! Scans the pre-opened USB sysfs directory using `lemnos_linux_sys::dir` (`getdents64` +
//! `openat`) into fixed internal buffers so steady-state reads perform zero heap allocations even
//! as devices attach or detach.
//!
//! Settings from the device's `config` in the board file:
//!
//! - `sys_usb` (string, optional): USB sysfs devices directory (default `"/sys/bus/usb/devices"`).

#![forbid(unsafe_code)]

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::fd::AsFd;
use std::path::Path;

use lemnos_contract_system_usb::{SystemUsb, UsbSummary};
use lemnos_core::{
    Config, ConfigError, Description, Health, HostOwned, Item, Key, Kind, Lifecycle, MethodId,
    RefusalKind, Result, Status, driver,
};
use lemnos_linux_sys::dir;

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

const DEFAULT_SYS_USB: &str = "/sys/bus/usb/devices";
const DIR_BUF_LEN: usize = 4096;
const ATTR_BUF_LEN: usize = 64;

const KEYS: &[Key] = &[Key::optional("sys_usb", Kind::Str)];

/// Linux `/sys/bus/usb/devices` summary driver serving `system.usb/1`.
#[driver("linux-usb", provides = [SystemUsb])]
pub struct LinuxUsb {
    usb_dir: File,
    dir_buf: [u8; DIR_BUF_LEN],
    attr_buf: [u8; ATTR_BUF_LEN],
    location: String,
    read_failed: bool,
}

impl LinuxUsb {
    /// Opens a USB sysfs devices directory directly for tests and allocation proofs.
    pub fn open(sys_usb: &Path) -> Result<Self> {
        let usb_dir = File::open(sys_usb).map_err(|_| Status::NO_DEVICE)?;
        Ok(Self {
            usb_dir,
            dir_buf: [0; DIR_BUF_LEN],
            attr_buf: [0; ATTR_BUF_LEN],
            location: sys_usb.display().to_string(),
            read_failed: false,
        })
    }

    fn scan(&mut self) -> Result<UsbSummary> {
        let mut summary = UsbSummary::default();
        let attr_buf = &mut self.attr_buf;
        let dir_fd = self.usb_dir.as_fd();

        dir::for_each_entry(dir_fd, &mut self.dir_buf, |name| {
            let raw = name.to_bytes();
            // Skip USB interface entries (e.g. `1-1:1.0`); only inspect device and root-hub dirs.
            if raw.contains(&b':') {
                return;
            }
            let Ok(sub) = dir::open_dir_at(dir_fd, name) else {
                return;
            };
            let sub_fd = sub.as_fd();
            // Require `idVendor` so non-device entries are ignored.
            if read_trimmed_at(sub_fd, c"idVendor", attr_buf).is_none() {
                return;
            }

            if raw.starts_with(b"usb") {
                summary.root_hub_count = summary.root_hub_count.saturating_add(1);
                return;
            }

            summary.device_count = summary.device_count.saturating_add(1);

            if let Some(speed_text) = read_trimmed_at(sub_fd, c"speed", attr_buf) {
                match parse_speed_tier(speed_text) {
                    SpeedTier::Super => {
                        summary.super_speed_count = summary.super_speed_count.saturating_add(1);
                    }
                    SpeedTier::High => {
                        summary.high_speed_count = summary.high_speed_count.saturating_add(1);
                    }
                    SpeedTier::FullOrLow => {
                        summary.full_or_low_speed_count =
                            summary.full_or_low_speed_count.saturating_add(1);
                    }
                    SpeedTier::Unknown => {}
                }
            }

            if let Some(cfg_text) = read_trimmed_at(sub_fd, c"bConfigurationValue", attr_buf)
                && cfg_text.parse::<u32>().is_ok_and(|v| v > 0)
            {
                summary.configured_count = summary.configured_count.saturating_add(1);
            }

            if let Some(pwr_text) = read_trimmed_at(sub_fd, c"bMaxPower", attr_buf)
                && let Some(ma) = parse_max_power_ma(pwr_text)
            {
                summary.max_power_ma = summary.max_power_ma.saturating_add(ma);
            }
        })
        .map_err(|_| Status::IO)?;

        Ok(summary)
    }
}

impl Lifecycle for LinuxUsb {
    type Needs = LinuxUsbNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if cfg.str("sys_usb").is_some_and(str::is_empty) {
            return Err(ConfigError::new("sys_usb", "must not be empty"));
        }
        Ok(())
    }

    fn start(_needs: LinuxUsbNeeds, cfg: &Config<'_>) -> Result<Self> {
        let root = cfg.str("sys_usb").unwrap_or(DEFAULT_SYS_USB);
        let usb_dir = File::open(root).map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                cfg.refuse(
                    Status::NO_DEVICE,
                    RefusalKind::Absent,
                    format_args!("no USB sysfs directory at {root}"),
                )
            } else {
                cfg.refuse(
                    Status::IO,
                    RefusalKind::Failed,
                    format_args!("cannot open USB sysfs directory at {root}"),
                )
            }
        })?;
        Ok(Self {
            usb_dir,
            dir_buf: [0; DIR_BUF_LEN],
            attr_buf: [0; ATTR_BUF_LEN],
            location: root.to_string(),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("USB sysfs scan failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        for name in [
            "device_count",
            "root_hub_count",
            "super_speed_count",
            "high_speed_count",
            "full_or_low_speed_count",
            "configured_count",
            "max_power_ma",
        ] {
            out.add(Item::value(name, READ).dimensionless().field(name).step(1));
        }
    }
}

impl SystemUsb for LinuxUsb {
    fn read(&mut self) -> Result<UsbSummary> {
        match self.scan() {
            Ok(summary) => {
                self.read_failed = false;
                Ok(summary)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

fn read_trimmed_at<'a>(
    sub: std::os::fd::BorrowedFd<'_>,
    attr: &CStr,
    buf: &'a mut [u8; ATTR_BUF_LEN],
) -> Option<&'a str> {
    let n = dir::read_file_at(sub, attr, buf).ok()?;
    let text = core::str::from_utf8(&buf[..n]).ok()?.trim();
    (!text.is_empty()).then_some(text)
}

enum SpeedTier {
    Super,
    High,
    FullOrLow,
    Unknown,
}

fn parse_speed_tier(text: &str) -> SpeedTier {
    if text == "1.5" {
        return SpeedTier::FullOrLow;
    }
    let Ok(mbps) = text.parse::<u32>() else {
        return SpeedTier::Unknown;
    };
    if mbps >= 5000 {
        SpeedTier::Super
    } else if mbps >= 480 {
        SpeedTier::High
    } else if mbps > 0 {
        SpeedTier::FullOrLow
    } else {
        SpeedTier::Unknown
    }
}

/// Parses Linux USB `bMaxPower` text such as `"500mA"` or `"100 mA"` into milliamps.
fn parse_max_power_ma(text: &str) -> Option<u32> {
    let digits = text
        .strip_suffix("mA")
        .or_else(|| text.strip_suffix("ma"))
        .unwrap_or(text)
        .trim();
    digits.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct FakeUsb(PathBuf);

    impl FakeUsb {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lemnos-linux-usb-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn add_dev(&self, name: &str, vid: &str, speed: &str, cfg: &str, power: &str) {
            let d = self.0.join(name);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("idVendor"), format!("{vid}\n")).unwrap();
            fs::write(d.join("speed"), format!("{speed}\n")).unwrap();
            fs::write(d.join("bConfigurationValue"), format!("{cfg}\n")).unwrap();
            fs::write(d.join("bMaxPower"), format!("{power}\n")).unwrap();
        }
    }

    impl Drop for FakeUsb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn summarizes_root_hubs_speeds_power_and_ignores_interfaces() {
        let usb = FakeUsb::new("summary");
        usb.add_dev("usb1", "1d6b", "480", "1", "0mA");
        usb.add_dev("usb2", "1d6b", "5000", "1", "0mA");
        usb.add_dev("1-1", "046d", "12", "1", "100mA");
        usb.add_dev("1-2", "1234", "480", "1", "500mA");
        usb.add_dev("2-1", "abcd", "5000", "1", "896mA");
        // Interface entry (contains ':') must be ignored.
        fs::create_dir_all(usb.0.join("1-1:1.0")).unwrap();
        fs::write(usb.0.join("1-1:1.0/bInterfaceClass"), "03\n").unwrap();

        let root = usb.0.to_str().unwrap();
        let entries = [("sys_usb", ConfigValue::Str(root))];
        let cfg = Config::new(&entries).for_host_owned();
        LinuxUsb::check_config(&cfg).unwrap();
        let mut drv = LinuxUsb::start(LinuxUsbNeeds {}, &cfg).unwrap();
        let s = drv.read().unwrap();
        assert_eq!(s.root_hub_count, 2);
        assert_eq!(s.device_count, 3);
        assert_eq!(s.super_speed_count, 1);
        assert_eq!(s.high_speed_count, 1);
        assert_eq!(s.full_or_low_speed_count, 1);
        assert_eq!(s.configured_count, 3);
        assert_eq!(s.max_power_ma, 1496);
        assert!(matches!(drv.health(), Health::Ok));
    }
}
