//! Zero-allocation Linux `/sys/class/hwmon` sensor readers.
//!
//! Provides three read-only drivers matching a hwmon device by directory (`hwmon = "hwmon0"`) or
//! kernel name (`name = "ina238"`), pre-opening attribute handles at bind so steady-state reads
//! perform zero heap allocations:
//!
//! - `hwmon-power` (`power-monitor/1`): reads `in<N>_input` (mV), optional `curr<N>_input` (mA),
//!   and optional `power<N>_input` (uW).
//! - `hwmon-temperature` (`temperature/1`): reads `temp<N>_input` (millidegrees Celsius).
//! - `hwmon-voltage` (`voltage/1`): reads `in<N>_input` (mV) in volts.

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use lemnos_contract_power_monitor::{PowerMonitor, PowerReading};
use lemnos_contract_temperature::Temperature;
use lemnos_contract_voltage::Voltage;
use lemnos_core::{
    Config, ConfigError, Description, Health, HostOwned, Item, Key, Kind, Lifecycle, MethodId,
    RefusalKind, Result, Status, Unit, driver,
};

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

const DEFAULT_SYS_ROOT: &str = "/sys";
const MAX_CHANNEL: i64 = 64;
const SMALL: usize = 64;

const POWER_KEYS: &[Key] = &[
    Key::optional("hwmon", Kind::Str),
    Key::optional("name", Kind::Str),
    Key::optional("sys_root", Kind::Str),
    Key::optional("voltage_channel", Kind::Int),
    Key::optional("current_channel", Kind::Int),
    Key::optional("power_channel", Kind::Int),
    Key::optional("warn_below_v", Kind::Float),
    Key::optional("warn_above_v", Kind::Float),
];

const TEMP_KEYS: &[Key] = &[
    Key::optional("hwmon", Kind::Str),
    Key::optional("name", Kind::Str),
    Key::optional("sys_root", Kind::Str),
    Key::optional("channel", Kind::Int),
    Key::optional("min_c", Kind::Int),
    Key::optional("max_c", Kind::Int),
    Key::optional("warn_below_c", Kind::Int),
    Key::optional("warn_above_c", Kind::Int),
];

const VOLTAGE_KEYS: &[Key] = &[
    Key::optional("hwmon", Kind::Str),
    Key::optional("name", Kind::Str),
    Key::optional("sys_root", Kind::Str),
    Key::optional("channel", Kind::Int),
    Key::optional("warn_below_v", Kind::Float),
    Key::optional("warn_above_v", Kind::Float),
];

fn check_selector<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
    let hwmon = cfg.str("hwmon");
    let name = cfg.str("name");
    if hwmon.is_some_and(str::is_empty) {
        return Err(ConfigError::new("hwmon", "must not be empty"));
    }
    if name.is_some_and(str::is_empty) {
        return Err(ConfigError::new("name", "must not be empty"));
    }
    if hwmon.is_none() && name.is_none() {
        return Err(ConfigError::new(
            "hwmon",
            "one of `hwmon` or `name` is required",
        ));
    }
    if hwmon.is_some() && name.is_some() {
        return Err(ConfigError::new(
            "name",
            "set only one of `hwmon` or `name`",
        ));
    }
    if cfg.str("sys_root").is_some_and(str::is_empty) {
        return Err(ConfigError::new("sys_root", "must not be empty"));
    }
    Ok(())
}

fn check_channel<'a>(
    cfg: &Config<'a>,
    key: &'static str,
    min: i64,
) -> core::result::Result<(), ConfigError<'a>> {
    if let Some(ch) = cfg.int(key)
        && !(min..=MAX_CHANNEL).contains(&ch)
    {
        return Err(ConfigError::new(key, "channel out of range"));
    }
    Ok(())
}

/// Finds the hwmon directory under `<sys_root>/class/hwmon` matching `hwmon` or `name`.
fn find_hwmon_dir(cfg: &Config<'_>) -> Result<PathBuf> {
    let sys_root = Path::new(cfg.str("sys_root").unwrap_or(DEFAULT_SYS_ROOT));
    let class_dir = sys_root.join("class/hwmon");

    if let Some(dir_name) = cfg.str("hwmon") {
        let dir = class_dir.join(dir_name);
        if dir.is_dir() {
            return Ok(dir);
        }
        return Err(cfg.refuse(
            Status::NO_DEVICE,
            RefusalKind::Absent,
            format_args!("no hwmon device at {}", dir.display()),
        ));
    }

    let want = cfg.str("name").ok_or(Status::INVALID_ARGUMENT)?;
    let entries = fs::read_dir(&class_dir).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            cfg.refuse(
                Status::NO_DEVICE,
                RefusalKind::Absent,
                format_args!("no hwmon class at {}", class_dir.display()),
            )
        } else {
            cfg.refuse(
                Status::IO,
                RefusalKind::Failed,
                format_args!("cannot list {}", class_dir.display()),
            )
        }
    })?;

    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();

    for dir in dirs {
        if let Ok(text) = fs::read_to_string(dir.join("name"))
            && text.trim() == want
        {
            return Ok(dir);
        }
    }

    Err(cfg.refuse(
        Status::NO_DEVICE,
        RefusalKind::Absent,
        format_args!("no hwmon device named {want}"),
    ))
}

fn open_attr(cfg: &Config<'_>, dir: &Path, attr: &str) -> Result<File> {
    let path = dir.join(attr);
    File::open(&path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            cfg.refuse(
                Status::NO_DEVICE,
                RefusalKind::Absent,
                format_args!("no attribute {}", path.display()),
            )
        } else {
            cfg.refuse(
                Status::IO,
                RefusalKind::Failed,
                format_args!("cannot open {}", path.display()),
            )
        }
    })
}

/// Reads a signed integer attribute from a pre-opened sysfs file with zero heap allocations.
fn read_i64(file: &mut File, buf: &mut [u8; SMALL]) -> Result<i64> {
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
    let text = core::str::from_utf8(&buf[..total])
        .map_err(|_| Status::IO)?
        .trim();
    text.parse::<i64>().map_err(|_| Status::IO)
}

/// Linux hwmon power rail driver serving `power-monitor/1`.
#[driver("hwmon-power", provides = [PowerMonitor])]
pub struct HwmonPower {
    voltage: File,
    current: Option<File>,
    power: Option<File>,
    buf: [u8; SMALL],
    location: String,
    warn_below_v: Option<f64>,
    warn_above_v: Option<f64>,
    read_failed: bool,
}

impl HwmonPower {
    /// Opens hwmon attribute files directly for tests and allocation proofs.
    pub fn open(
        dir: &Path,
        voltage_ch: u8,
        current_ch: Option<u8>,
        power_ch: Option<u8>,
    ) -> Result<Self> {
        let voltage =
            File::open(dir.join(format!("in{voltage_ch}_input"))).map_err(|_| Status::NO_DEVICE)?;
        let current = match current_ch {
            Some(ch) => Some(
                File::open(dir.join(format!("curr{ch}_input"))).map_err(|_| Status::NO_DEVICE)?,
            ),
            None => None,
        };
        let power = match power_ch {
            Some(ch) => Some(
                File::open(dir.join(format!("power{ch}_input"))).map_err(|_| Status::NO_DEVICE)?,
            ),
            None => None,
        };
        Ok(Self {
            voltage,
            current,
            power,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            warn_below_v: None,
            warn_above_v: None,
            read_failed: false,
        })
    }

    fn read_inner(&mut self) -> Result<PowerReading> {
        let mv = read_i64(&mut self.voltage, &mut self.buf)?;
        let bus_v = (mv as f64 / 1_000.0) as f32;
        let current_a = match self.current.as_mut() {
            Some(file) => (read_i64(file, &mut self.buf)? as f64 / 1_000.0) as f32,
            None => 0.0,
        };
        let power_w = match self.power.as_mut() {
            Some(file) => (read_i64(file, &mut self.buf)? as f64 / 1_000_000.0) as f32,
            None => bus_v * current_a,
        };
        Ok(PowerReading {
            bus_v,
            shunt_v: 0.0,
            current_a,
            power_w,
        })
    }
}

impl Lifecycle for HwmonPower {
    type Needs = HwmonPowerNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(POWER_KEYS)?;
        check_selector(cfg)?;
        check_channel(cfg, "voltage_channel", 0)?;
        check_channel(cfg, "current_channel", 1)?;
        check_channel(cfg, "power_channel", 1)?;
        Ok(())
    }

    fn start(_needs: HwmonPowerNeeds, cfg: &Config<'_>) -> Result<Self> {
        let dir = find_hwmon_dir(cfg)?;
        let v_ch = cfg.int("voltage_channel").unwrap_or(1);
        let voltage = open_attr(cfg, &dir, &format!("in{v_ch}_input"))?;
        let current = match cfg.int("current_channel") {
            Some(ch) => Some(open_attr(cfg, &dir, &format!("curr{ch}_input"))?),
            None => None,
        };
        let power = match cfg.int("power_channel") {
            Some(ch) => Some(open_attr(cfg, &dir, &format!("power{ch}_input"))?),
            None => None,
        };
        Ok(Self {
            voltage,
            current,
            power,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            warn_below_v: cfg.float("warn_below_v"),
            warn_above_v: cfg.float("warn_above_v"),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("hwmon power read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        let mut bus = Item::value("bus_voltage", READ)
            .unit(Unit::Volt, 0)
            .field("bus_v");
        if let Some(low) = self.warn_below_v {
            bus = bus.warn_below(low.round() as i64);
        }
        if let Some(high) = self.warn_above_v {
            bus = bus.warn_above(high.round() as i64);
        }
        out.add(bus);
        out.add(
            Item::value("current", READ)
                .unit(Unit::Ampere, 0)
                .field("current_a"),
        );
        out.add(
            Item::value("power", READ)
                .unit(Unit::Watt, 0)
                .field("power_w"),
        );
    }
}

impl PowerMonitor for HwmonPower {
    fn read(&mut self) -> Result<PowerReading> {
        match self.read_inner() {
            Ok(reading) => {
                self.read_failed = false;
                Ok(reading)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

/// Linux hwmon temperature channel driver serving `temperature/1`.
#[driver("hwmon-temperature", provides = [Temperature])]
pub struct HwmonTemperature {
    temp: File,
    buf: [u8; SMALL],
    location: String,
    min_c: Option<i64>,
    max_c: Option<i64>,
    warn_below_c: Option<i64>,
    warn_above_c: Option<i64>,
    read_failed: bool,
}

impl HwmonTemperature {
    /// Opens `temp<ch>_input` under `dir` directly for tests and allocation proofs.
    pub fn open(dir: &Path, channel: u8) -> Result<Self> {
        let temp =
            File::open(dir.join(format!("temp{channel}_input"))).map_err(|_| Status::NO_DEVICE)?;
        Ok(Self {
            temp,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            min_c: None,
            max_c: None,
            warn_below_c: None,
            warn_above_c: None,
            read_failed: false,
        })
    }
}

impl Lifecycle for HwmonTemperature {
    type Needs = HwmonTemperatureNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(TEMP_KEYS)?;
        check_selector(cfg)?;
        check_channel(cfg, "channel", 1)?;
        if matches!((cfg.int("min_c"), cfg.int("max_c")), (Some(min), Some(max)) if min > max) {
            return Err(ConfigError::new("min_c", "must not be above max_c"));
        }
        Ok(())
    }

    fn start(_needs: HwmonTemperatureNeeds, cfg: &Config<'_>) -> Result<Self> {
        let dir = find_hwmon_dir(cfg)?;
        let ch = cfg.int("channel").unwrap_or(1);
        let temp = open_attr(cfg, &dir, &format!("temp{ch}_input"))?;
        Ok(Self {
            temp,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            min_c: cfg.int("min_c"),
            max_c: cfg.int("max_c"),
            warn_below_c: cfg.int("warn_below_c"),
            warn_above_c: cfg.int("warn_above_c"),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("hwmon temperature read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        let mut item = Item::value("temperature", READ).unit(Unit::DegreeCelsius, 0);
        if let (Some(min), Some(max)) = (self.min_c, self.max_c) {
            item = item.range(min, max);
        }
        if let Some(low) = self.warn_below_c {
            item = item.warn_below(low);
        }
        if let Some(high) = self.warn_above_c {
            item = item.warn_above(high);
        }
        out.add(item);
    }
}

impl Temperature for HwmonTemperature {
    fn read(&mut self) -> Result<f32> {
        match read_i64(&mut self.temp, &mut self.buf) {
            Ok(milli_c) => {
                self.read_failed = false;
                Ok((milli_c as f64 / 1_000.0) as f32)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

/// Linux hwmon single voltage channel driver serving `voltage/1`.
#[driver("hwmon-voltage", provides = [Voltage])]
pub struct HwmonVoltage {
    voltage: File,
    buf: [u8; SMALL],
    location: String,
    warn_below_v: Option<f64>,
    warn_above_v: Option<f64>,
    read_failed: bool,
}

impl HwmonVoltage {
    /// Opens `in<ch>_input` under `dir` directly for tests and allocation proofs.
    pub fn open(dir: &Path, channel: u8) -> Result<Self> {
        let voltage =
            File::open(dir.join(format!("in{channel}_input"))).map_err(|_| Status::NO_DEVICE)?;
        Ok(Self {
            voltage,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            warn_below_v: None,
            warn_above_v: None,
            read_failed: false,
        })
    }
}

impl Lifecycle for HwmonVoltage {
    type Needs = HwmonVoltageNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(VOLTAGE_KEYS)?;
        check_selector(cfg)?;
        check_channel(cfg, "channel", 0)?;
        Ok(())
    }

    fn start(_needs: HwmonVoltageNeeds, cfg: &Config<'_>) -> Result<Self> {
        let dir = find_hwmon_dir(cfg)?;
        let ch = cfg.int("channel").unwrap_or(0);
        let voltage = open_attr(cfg, &dir, &format!("in{ch}_input"))?;
        Ok(Self {
            voltage,
            buf: [0; SMALL],
            location: dir.display().to_string(),
            warn_below_v: cfg.float("warn_below_v"),
            warn_above_v: cfg.float("warn_above_v"),
            read_failed: false,
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("hwmon voltage read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        let mut item = Item::value("voltage", READ).unit(Unit::Volt, 0);
        if let Some(low) = self.warn_below_v {
            item = item.warn_below(low.round() as i64);
        }
        if let Some(high) = self.warn_above_v {
            item = item.warn_above(high.round() as i64);
        }
        out.add(item);
    }
}

impl Voltage for HwmonVoltage {
    fn read(&mut self) -> Result<f32> {
        match read_i64(&mut self.voltage, &mut self.buf) {
            Ok(mv) => {
                self.read_failed = false;
                Ok((mv as f64 / 1_000.0) as f32)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct FakeSys(PathBuf);

    impl FakeSys {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lemnos-hwmon-sensor-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("class/hwmon/hwmon0")).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, text).unwrap();
        }
    }

    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn hwmon_power_matches_by_name_and_reads_voltage_current_and_power() {
        let sys = FakeSys::new("power");
        sys.write("class/hwmon/hwmon0/name", "railmon\n");
        sys.write("class/hwmon/hwmon0/in1_input", "12050\n");
        sys.write("class/hwmon/hwmon0/curr1_input", "1500\n");
        sys.write("class/hwmon/hwmon0/power1_input", "18075000\n");

        let root = sys.0.to_str().unwrap();
        let entries = [
            ("name", ConfigValue::Str("railmon")),
            ("sys_root", ConfigValue::Str(root)),
            ("voltage_channel", ConfigValue::Int(1)),
            ("current_channel", ConfigValue::Int(1)),
            ("power_channel", ConfigValue::Int(1)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        HwmonPower::check_config(&cfg).unwrap();
        let mut drv = HwmonPower::start(HwmonPowerNeeds {}, &cfg).unwrap();
        let reading = drv.read().unwrap();
        assert!((reading.bus_v - 12.05).abs() < 1e-3);
        assert!((reading.current_a - 1.5).abs() < 1e-3);
        assert!((reading.power_w - 18.075).abs() < 1e-2);
        assert!(matches!(drv.health(), Health::Ok));
    }

    #[test]
    fn hwmon_power_computes_watts_when_power_channel_omitted() {
        let sys = FakeSys::new("power-calc");
        sys.write("class/hwmon/hwmon0/name", "railmon\n");
        sys.write("class/hwmon/hwmon0/in0_input", "5000\n");
        sys.write("class/hwmon/hwmon0/curr1_input", "2000\n");

        let root = sys.0.to_str().unwrap();
        let entries = [
            ("hwmon", ConfigValue::Str("hwmon0")),
            ("sys_root", ConfigValue::Str(root)),
            ("voltage_channel", ConfigValue::Int(0)),
            ("current_channel", ConfigValue::Int(1)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        let mut drv = HwmonPower::start(HwmonPowerNeeds {}, &cfg).unwrap();
        let reading = drv.read().unwrap();
        assert!((reading.bus_v - 5.0).abs() < 1e-3);
        assert!((reading.current_a - 2.0).abs() < 1e-3);
        assert!((reading.power_w - 10.0).abs() < 1e-2);
    }

    #[test]
    fn hwmon_temperature_reads_millidegrees_and_recovers_health() {
        let sys = FakeSys::new("temp");
        sys.write("class/hwmon/hwmon0/name", "soc_temp\n");
        sys.write("class/hwmon/hwmon0/temp1_input", "47250\n");

        let root = sys.0.to_str().unwrap();
        let entries = [
            ("name", ConfigValue::Str("soc_temp")),
            ("sys_root", ConfigValue::Str(root)),
            ("channel", ConfigValue::Int(1)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        HwmonTemperature::check_config(&cfg).unwrap();
        let mut drv = HwmonTemperature::start(HwmonTemperatureNeeds {}, &cfg).unwrap();
        assert!((drv.read().unwrap() - 47.25).abs() < 1e-3);
        assert!(matches!(drv.health(), Health::Ok));

        // Corrupt the attribute, observe Degraded, then restore and verify recovery to Ok.
        sys.write("class/hwmon/hwmon0/temp1_input", "bad\n");
        assert_eq!(drv.read(), Err(Status::IO));
        assert!(matches!(drv.health(), Health::Degraded(_)));

        sys.write("class/hwmon/hwmon0/temp1_input", "51000\n");
        assert!((drv.read().unwrap() - 51.0).abs() < 1e-3);
        assert!(matches!(drv.health(), Health::Ok));
    }

    #[test]
    fn hwmon_voltage_reads_channel_zero_and_refuses_bad_config() {
        let sys = FakeSys::new("volt");
        sys.write("class/hwmon/hwmon0/name", "adc0\n");
        sys.write("class/hwmon/hwmon0/in0_input", "3312\n");

        let root = sys.0.to_str().unwrap();
        let entries = [
            ("name", ConfigValue::Str("adc0")),
            ("sys_root", ConfigValue::Str(root)),
            ("channel", ConfigValue::Int(0)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        HwmonVoltage::check_config(&cfg).unwrap();
        let mut drv = HwmonVoltage::start(HwmonVoltageNeeds {}, &cfg).unwrap();
        assert!((drv.read().unwrap() - 3.312).abs() < 1e-3);

        let empty = Config::new(&[]);
        assert!(HwmonVoltage::check_config(&empty).is_err());

        let both = [
            ("hwmon", ConfigValue::Str("hwmon0")),
            ("name", ConfigValue::Str("adc0")),
        ];
        assert!(HwmonVoltage::check_config(&Config::new(&both)).is_err());
    }
}
