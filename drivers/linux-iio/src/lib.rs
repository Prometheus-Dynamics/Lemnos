//! Pure-userspace Linux Industrial I/O (IIO) sysfs IMU driver serving `accelerometer/1` and
//! `gyroscope/1`.
//!
//! Reads standard Linux IIO sysfs attributes (`in_accel_{x,y,z}_{raw,scale,offset,input}` in m/s²
//! and `in_anglvel_{x,y,z}_{raw,scale,offset,input}` in rad/s) without opening raw bus nodes or
//! writing any sysfs attributes, so it is safe on host-owned boards (`owner = "host"`).
//!
//! When no matching IIO IMU exists (or the device lacks 3-axis accelerometer and gyroscope
//! channels), bind refuses cleanly with `RefusalKind::Absent` rather than fabricating zero data.
//!
//! Settings from the device's `config` in the board file (all optional):
//!
//! - `path`: explicit IIO device directory, for example `"/sys/bus/iio/devices/iio:device0"`.
//! - `sys_iio`: IIO devices root directory (default `"/sys/bus/iio/devices"`).
//! - `name`: match `<dir>/name` under `sys_iio` (for example `"icm42688"` or `"lsm6dso"`).
//!   When neither `path` nor `name` is set, picks the first `iio:device*` under `sys_iio` that
//!   exposes both 3-axis accelerometer and 3-axis gyroscope channels.

#![forbid(unsafe_code)]

use lemnos_axis_cal::{Correction, Sensor};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_core::{
    Config, ConfigError, Description, Health, HostOwned, Item, Key, Kind, Lifecycle, MethodId,
    Reading, RefusalKind, Result, Status, Unit, Vector3, driver,
};

const ACCEL_READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};
const GYRO_READ: MethodId = MethodId {
    contract: 1,
    method: 1,
};

const DEFAULT_SYS_IIO: &str = "/sys/bus/iio/devices";
const BUF_LEN: usize = 64;

const KEYS: &[Key] = &[
    Key::optional("path", Kind::Str),
    Key::optional("sys_iio", Kind::Str),
    Key::optional("name", Kind::Str),
    Key::optional("accel_cal_offset_x", Kind::Float),
    Key::optional("accel_cal_offset_y", Kind::Float),
    Key::optional("accel_cal_offset_z", Kind::Float),
    Key::optional("accel_cal_matrix_xx", Kind::Float),
    Key::optional("accel_cal_matrix_xy", Kind::Float),
    Key::optional("accel_cal_matrix_xz", Kind::Float),
    Key::optional("accel_cal_matrix_yx", Kind::Float),
    Key::optional("accel_cal_matrix_yy", Kind::Float),
    Key::optional("accel_cal_matrix_yz", Kind::Float),
    Key::optional("accel_cal_matrix_zx", Kind::Float),
    Key::optional("accel_cal_matrix_zy", Kind::Float),
    Key::optional("accel_cal_matrix_zz", Kind::Float),
    Key::optional("gyro_cal_offset_x", Kind::Float),
    Key::optional("gyro_cal_offset_y", Kind::Float),
    Key::optional("gyro_cal_offset_z", Kind::Float),
    Key::optional("gyro_cal_matrix_xx", Kind::Float),
    Key::optional("gyro_cal_matrix_xy", Kind::Float),
    Key::optional("gyro_cal_matrix_xz", Kind::Float),
    Key::optional("gyro_cal_matrix_yx", Kind::Float),
    Key::optional("gyro_cal_matrix_yy", Kind::Float),
    Key::optional("gyro_cal_matrix_yz", Kind::Float),
    Key::optional("gyro_cal_matrix_zx", Kind::Float),
    Key::optional("gyro_cal_matrix_zy", Kind::Float),
    Key::optional("gyro_cal_matrix_zz", Kind::Float),
];

/// The unit's calibration of `sensor` from its settings (`lemnos-axis-cal`): `None` when it has none.
fn calibration<'a>(
    cfg: &Config<'a>,
    sensor: Sensor,
) -> core::result::Result<Option<Correction>, ConfigError<'a>> {
    Correction::from_settings(sensor, |key| cfg.float(key))
        .map_err(|e| ConfigError::new(e.key(), e.words()))
}

/// A reading through an optional calibration.
fn corrected(cal: Option<&Correction>, v: Vector3) -> Vector3 {
    let [x, y, z] = lemnos_axis_cal::apply(cal, [v.x, v.y, v.z]);
    Vector3 { x, y, z }
}

struct AxisChannel {
    file: File,
    scale: f64,
    offset: f64,
}

impl AxisChannel {
    fn open(dir: &Path, prefix: &str, axis: char) -> io::Result<Self> {
        let input_path = dir.join(format!("{prefix}_{axis}_input"));
        if let Ok(file) = File::open(&input_path) {
            return Ok(Self {
                file,
                scale: 1.0,
                offset: 0.0,
            });
        }
        let raw_path = dir.join(format!("{prefix}_{axis}_raw"));
        let file = File::open(&raw_path)?;
        let scale = read_opt_f64(&dir.join(format!("{prefix}_{axis}_scale")))?
            .or(read_opt_f64(&dir.join(format!("{prefix}_scale")))?)
            .unwrap_or(1.0);
        let offset = read_opt_f64(&dir.join(format!("{prefix}_{axis}_offset")))?
            .or(read_opt_f64(&dir.join(format!("{prefix}_offset")))?)
            .unwrap_or(0.0);
        Ok(Self {
            file,
            scale,
            offset,
        })
    }

    fn read_si(&self, buf: &mut [u8; BUF_LEN]) -> Result<f32> {
        let raw = read_f64_from_file(&self.file, buf)?;
        let si = (raw + self.offset) * self.scale;
        if !si.is_finite() {
            return Err(Status::IO);
        }
        Ok(si as f32)
    }
}

struct Triad {
    axes: [AxisChannel; 3],
}

impl Triad {
    fn open(dir: &Path, prefix: &str) -> io::Result<Self> {
        Ok(Self {
            axes: [
                AxisChannel::open(dir, prefix, 'x')?,
                AxisChannel::open(dir, prefix, 'y')?,
                AxisChannel::open(dir, prefix, 'z')?,
            ],
        })
    }

    fn read(&mut self, buf: &mut [u8; BUF_LEN]) -> Result<Vector3> {
        Ok(Vector3 {
            x: self.axes[0].read_si(buf)?,
            y: self.axes[1].read_si(buf)?,
            z: self.axes[2].read_si(buf)?,
        })
    }
}

/// Linux IIO sysfs 6-axis IMU driver serving `accelerometer/1` and `gyroscope/1`.
#[driver("linux-iio-imu", provides = [Accelerometer, Gyroscope])]
pub struct LinuxIioImu {
    accel: Triad,
    gyro: Triad,
    buf: [u8; BUF_LEN],
    location: String,
    faulted: bool,
    /// The unit's calibrations, which every reading goes through.
    accel_cal: Option<Correction>,
    gyro_cal: Option<Correction>,
}

impl LinuxIioImu {
    /// Opens an IIO IMU sysfs directory directly for tests and allocation proofs.
    pub fn open_dir(dir: &Path) -> Result<Self> {
        let accel = Triad::open(dir, "in_accel").map_err(|e| io_status(&e))?;
        let gyro = Triad::open(dir, "in_anglvel").map_err(|e| io_status(&e))?;
        Ok(Self {
            accel,
            gyro,
            buf: [0; BUF_LEN],
            location: dir.display().to_string(),
            faulted: false,
            accel_cal: None,
            gyro_cal: None,
        })
    }
}

impl Lifecycle for LinuxIioImu {
    type Needs = LinuxIioImuNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        calibration(cfg, Sensor::Accel)?;
        calibration(cfg, Sensor::Gyro)?;
        if let Some(path) = cfg.str("path")
            && path.is_empty()
        {
            return Err(ConfigError::new("path", "must not be empty"));
        }
        if let Some(name) = cfg.str("name")
            && name.is_empty()
        {
            return Err(ConfigError::new("name", "must not be empty"));
        }
        Ok(())
    }

    fn start(_needs: LinuxIioImuNeeds, cfg: &Config<'_>) -> Result<Self> {
        let dir = if let Some(path) = cfg.str("path") {
            let p = PathBuf::from(path);
            if !p.is_dir() {
                return Err(cfg.refuse(
                    Status::NO_DEVICE,
                    RefusalKind::Absent,
                    format_args!("no IIO device at {path}"),
                ));
            }
            p
        } else {
            let root = Path::new(cfg.str("sys_iio").unwrap_or(DEFAULT_SYS_IIO));
            let wanted = cfg.str("name");
            match discover_iio_imu(root, wanted) {
                Ok(Some(p)) => p,
                Ok(None) => {
                    return Err(match wanted {
                        Some(name) => cfg.refuse(
                            Status::NO_DEVICE,
                            RefusalKind::Absent,
                            format_args!("no IIO IMU named {name:?} under {}", root.display()),
                        ),
                        None => cfg.refuse(
                            Status::NO_DEVICE,
                            RefusalKind::Absent,
                            format_args!("no IIO IMU under {}", root.display()),
                        ),
                    });
                }
                Err(error) => {
                    return Err(refuse_io(cfg, &error, root));
                }
            }
        };

        let accel = Triad::open(&dir, "in_accel").map_err(|error| refuse_io(cfg, &error, &dir))?;
        let gyro = Triad::open(&dir, "in_anglvel").map_err(|error| refuse_io(cfg, &error, &dir))?;
        Ok(Self {
            accel,
            gyro,
            buf: [0; BUF_LEN],
            location: dir.display().to_string(),
            faulted: false,
            accel_cal: calibration(cfg, Sensor::Accel).map_err(|_| Status::INVALID_ARGUMENT)?,
            gyro_cal: calibration(cfg, Sensor::Gyro).map_err(|_| Status::INVALID_ARGUMENT)?,
        })
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        for (name, field) in [("accel_x", "x"), ("accel_y", "y"), ("accel_z", "z")] {
            out.add(
                Item::value(name, ACCEL_READ)
                    .unit(Unit::MetrePerSecondSquared, 0)
                    .field(field)
                    .group("acceleration")
                    .reading(Reading::ThreeAxes),
            );
        }
        for (name, field) in [("gyro_x", "x"), ("gyro_y", "y"), ("gyro_z", "z")] {
            out.add(
                Item::value(name, GYRO_READ)
                    .unit(Unit::RadianPerSecond, 0)
                    .field(field)
                    .group("angular_rate")
                    .reading(Reading::ThreeAxes),
            );
        }
    }

    fn health(&self) -> Health {
        if self.faulted {
            Health::Degraded("IIO channel read failed; retried on each read")
        } else {
            Health::Ok
        }
    }
}

impl Accelerometer for LinuxIioImu {
    fn read(&mut self) -> Result<Vector3> {
        match self.accel.read(&mut self.buf) {
            Ok(v) => {
                self.faulted = false;
                Ok(corrected(self.accel_cal.as_ref(), v))
            }
            Err(status) => {
                self.faulted = true;
                Err(status)
            }
        }
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.accel_cal.as_ref()))
    }
}

impl Gyroscope for LinuxIioImu {
    fn read(&mut self) -> Result<Vector3> {
        match self.gyro.read(&mut self.buf) {
            Ok(v) => {
                self.faulted = false;
                Ok(corrected(self.gyro_cal.as_ref(), v))
            }
            Err(status) => {
                self.faulted = true;
                Err(status)
            }
        }
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.gyro_cal.as_ref()))
    }
}

/// Scans `root` (`/sys/bus/iio/devices`) in sorted order for an `iio:device*` matching `wanted`
/// (if set) that exposes both 3-axis accelerometer and 3-axis gyroscope channels.
fn discover_iio_imu(root: &Path, wanted: Option<&str>) -> io::Result<Option<PathBuf>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("iio:device") {
            candidates.push(entry.path());
        }
    }
    candidates.sort();
    for dir in candidates {
        if let Some(wanted) = wanted {
            let Ok(text) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            if text.trim() != wanted {
                continue;
            }
        }
        if has_triad(&dir, "in_accel") && has_triad(&dir, "in_anglvel") {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

fn has_triad(dir: &Path, prefix: &str) -> bool {
    ['x', 'y', 'z'].iter().all(|axis| {
        dir.join(format!("{prefix}_{axis}_raw")).is_file()
            || dir.join(format!("{prefix}_{axis}_input")).is_file()
    })
}

fn read_opt_f64(path: &Path) -> io::Result<Option<f64>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let value = text
        .trim()
        .parse::<f64>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "not a float"))?;
    if !value.is_finite() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "non-finite"));
    }
    Ok(Some(value))
}

fn read_f64_from_file(file: &File, buf: &mut [u8; BUF_LEN]) -> Result<f64> {
    let len = loop {
        match file.read_at(buf, 0) {
            Ok(n) => break n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(io_status(&error)),
        }
    };
    if len == buf.len() {
        return Err(Status::IO);
    }
    let text = core::str::from_utf8(&buf[..len]).map_err(|_| Status::IO)?;
    let value = text.trim().parse::<f64>().map_err(|_| Status::IO)?;
    if !value.is_finite() {
        return Err(Status::IO);
    }
    Ok(value)
}

fn refuse_io(cfg: &Config<'_>, error: &io::Error, path: &Path) -> Status {
    match error.kind() {
        io::ErrorKind::NotFound => cfg.refuse(
            Status::NO_DEVICE,
            RefusalKind::Absent,
            format_args!("IIO IMU channels absent at {}", path.display()),
        ),
        io::ErrorKind::PermissionDenied => cfg.refuse(
            Status::ACCESS,
            RefusalKind::Failed,
            format_args!("cannot open IIO IMU at {}", path.display()),
        ),
        _ => cfg.refuse(
            Status::IO,
            RefusalKind::Failed,
            format_args!("failed reading IIO IMU at {}", path.display()),
        ),
    }
}

fn io_status(error: &io::Error) -> Status {
    match error.kind() {
        io::ErrorKind::NotFound => Status::NO_DEVICE,
        io::ErrorKind::PermissionDenied => Status::ACCESS,
        _ => Status::IO,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    struct TempIio(PathBuf);

    impl TempIio {
        fn new(tag: &str) -> Self {
            let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("lemnos-linux-iio-{tag}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) {
            let p = self.0.join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(p, content).unwrap();
        }
    }

    impl Drop for TempIio {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn raw_scale_and_offset_channels_convert_to_si() {
        let root = TempIio::new("raw");
        root.write("iio:device0/name", "icm42688\n");
        root.write("iio:device0/in_accel_x_raw", "0\n");
        root.write("iio:device0/in_accel_y_raw", "100\n");
        root.write("iio:device0/in_accel_z_raw", "16384\n");
        root.write("iio:device0/in_accel_scale", "0.00059855\n");
        root.write("iio:device0/in_anglvel_x_raw", "10\n");
        root.write("iio:device0/in_anglvel_y_raw", "-20\n");
        root.write("iio:device0/in_anglvel_z_raw", "1000\n");
        root.write("iio:device0/in_anglvel_offset", "5\n");
        root.write("iio:device0/in_anglvel_scale", "0.001\n");

        let root_str = root.0.to_str().unwrap();
        let entries = [("sys_iio", ConfigValue::Str(root_str))];
        let cfg = Config::new(&entries).for_host_owned();
        assert!(LinuxIioImu::check_config(&cfg).is_ok());

        let mut imu = LinuxIioImu::start(LinuxIioImuNeeds {}, &cfg).unwrap();
        let a = Accelerometer::read(&mut imu).unwrap();
        assert!(a.x.abs() < 1e-6);
        assert!((a.y - 0.059855).abs() < 1e-5, "ay {}", a.y);
        assert!((a.z - 9.806643).abs() < 1e-3, "az {}", a.z);

        let g = Gyroscope::read(&mut imu).unwrap();
        assert!((g.x - 0.015).abs() < 1e-5, "gx {}", g.x);
        assert!((g.y - -0.015).abs() < 1e-5, "gy {}", g.y);
        assert!((g.z - 1.005).abs() < 1e-5, "gz {}", g.z);
        assert_eq!(imu.health(), Health::Ok);
        assert_eq!(
            Accelerometer::read_batch(&mut imu, &mut [0; 32]),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(
            Gyroscope::read_batch(&mut imu, &mut [0; 32]),
            Err(Status::NOT_SUPPORTED)
        );
    }

    #[test]
    fn processed_input_channels_and_name_discovery_work() {
        let root = TempIio::new("processed");
        // iio:device0 is an ADC without gyro channels — must be skipped.
        root.write("iio:device0/name", "adc0\n");
        root.write("iio:device0/in_voltage0_raw", "1234\n");
        // iio:device1 is the actual IMU with processed _input files.
        root.write("iio:device1/name", "lsm6dso\n");
        root.write("iio:device1/in_accel_x_input", "0.1\n");
        root.write("iio:device1/in_accel_y_input", "-0.2\n");
        root.write("iio:device1/in_accel_z_input", "9.81\n");
        root.write("iio:device1/in_anglvel_x_input", "0.01\n");
        root.write("iio:device1/in_anglvel_y_input", "-0.02\n");
        root.write("iio:device1/in_anglvel_z_input", "0.5\n");

        let root_str = root.0.to_str().unwrap();
        let entries = [
            ("sys_iio", ConfigValue::Str(root_str)),
            ("name", ConfigValue::Str("lsm6dso")),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        let mut imu = LinuxIioImu::start(LinuxIioImuNeeds {}, &cfg).unwrap();
        let a = Accelerometer::read(&mut imu).unwrap();
        let g = Gyroscope::read(&mut imu).unwrap();
        assert!((a.z - 9.81).abs() < 1e-4);
        assert!((g.z - 0.5).abs() < 1e-4);
    }

    #[test]
    fn missing_iio_imu_refuses_absent_and_never_fabricates_data() {
        let empty = TempIio::new("empty");
        // Non-IMU IIO device only.
        empty.write("iio:device0/name", "some_adc\n");
        empty.write("iio:device0/in_voltage0_raw", "42\n");

        let root_str = empty.0.to_str().unwrap();
        let entries = [("sys_iio", ConfigValue::Str(root_str))];
        let cfg = Config::new(&entries).for_host_owned();
        let err = LinuxIioImu::start(LinuxIioImuNeeds {}, &cfg).err();
        assert_eq!(err, Some(Status::NO_DEVICE));

        // Completely missing sys_iio root also refuses NO_DEVICE (Absent).
        let missing = empty.0.join("does-not-exist");
        let missing_str = missing.to_str().unwrap();
        let entries2 = [("sys_iio", ConfigValue::Str(missing_str))];
        let cfg2 = Config::new(&entries2).for_host_owned();
        assert_eq!(
            LinuxIioImu::start(LinuxIioImuNeeds {}, &cfg2).err(),
            Some(Status::NO_DEVICE)
        );
    }

    #[test]
    fn runtime_parse_error_degrades_health_and_recovers_on_next_read() {
        let root = TempIio::new("recover");
        root.write("iio:device0/in_accel_x_input", "0.0\n");
        root.write("iio:device0/in_accel_y_input", "0.0\n");
        root.write("iio:device0/in_accel_z_input", "9.8\n");
        root.write("iio:device0/in_anglvel_x_input", "0.0\n");
        root.write("iio:device0/in_anglvel_y_input", "0.0\n");
        root.write("iio:device0/in_anglvel_z_input", "0.0\n");

        let mut imu = LinuxIioImu::open_dir(&root.0.join("iio:device0")).unwrap();
        assert!(Accelerometer::read(&mut imu).is_ok());

        root.write("iio:device0/in_accel_z_input", "not-a-number\n");
        assert_eq!(Accelerometer::read(&mut imu), Err(Status::IO));
        assert!(matches!(imu.health(), Health::Degraded(_)));

        root.write("iio:device0/in_accel_z_input", "9.81\n");
        assert!((Accelerometer::read(&mut imu).unwrap().z - 9.81).abs() < 1e-4);
        assert_eq!(imu.health(), Health::Ok);
    }

    #[test]
    fn each_sensor_reads_through_its_own_calibration() {
        let root = TempIio::new("cal");
        root.write("iio:device0/name", "icm42688\n");
        root.write("iio:device0/in_accel_x_raw", "1000\n");
        root.write("iio:device0/in_accel_y_raw", "0\n");
        root.write("iio:device0/in_accel_z_raw", "0\n");
        root.write("iio:device0/in_accel_scale", "0.001\n");
        root.write("iio:device0/in_anglvel_x_raw", "10\n");
        root.write("iio:device0/in_anglvel_y_raw", "0\n");
        root.write("iio:device0/in_anglvel_z_raw", "0\n");
        root.write("iio:device0/in_anglvel_scale", "0.001\n");
        let root_str = root.0.to_str().unwrap();
        let accel = lemnos_axis_cal::Correction::new(
            Sensor::Accel,
            [0.25, 0.0, 0.0],
            [[2.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        )
        .unwrap();
        let mut entries: Vec<(&str, ConfigValue<'_>)> = accel
            .values()
            .into_iter()
            .map(|(k, v)| (k, ConfigValue::Float(v)))
            .collect();
        entries.push(("sys_iio", ConfigValue::Str(root_str)));
        let cfg = Config::new(&entries).for_host_owned();
        assert!(LinuxIioImu::check_config(&cfg).is_ok());
        let mut imu = LinuxIioImu::start(LinuxIioImuNeeds {}, &cfg).unwrap();
        let a = Accelerometer::read(&mut imu).unwrap();
        assert!((a.x - 2.0 * (1.0 - 0.25)).abs() < 1e-5, "ax {}", a.x);
        let g = Gyroscope::read(&mut imu).unwrap();
        assert!((g.x - 0.01).abs() < 1e-6, "gx {}", g.x);
        assert_eq!(Accelerometer::calibration(&mut imu).unwrap(), accel.id());
        assert_eq!(Gyroscope::calibration(&mut imu).unwrap(), 0);

        entries.retain(|(k, _)| *k != "accel_cal_offset_y");
        let err = LinuxIioImu::check_config(&Config::new(&entries)).unwrap_err();
        assert_eq!(err.key, "accel_cal_offset_y");
    }
}
