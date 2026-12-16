//! Orientation from an accelerometer, a gyroscope and, when the board wants
//! it, a magnetometer. The fusion filter is in [`fusion`].
//!
//! # Time
//!
//! The filter's time is the host's clock, not the caller's pace. A `read` takes
//! one sample of each input, reads the host clock once they are in hand, and
//! advances the filter by the time since its last successful sample. So the
//! output follows the motion, not the read pattern: the same turn read at 50 Hz,
//! at 200 Hz or at irregular intervals gives the same attitude. Each step is the
//! difference of two clock readings, so the steps add up to the elapsed time
//! whatever their lengths, and a read's own timing jitter does not bias an angle.
//!
//! The cases a clock can't settle are decided here:
//!
//! - **The first read.** The first usable accelerometer sample sets the attitude
//!   from gravity (and, in 9-axis, the heading from the magnetometer). No step
//!   exists yet, so nothing is integrated: the first read shows the tilt the
//!   sensors show, whatever the clock read before it.
//! - **A step of up to 0.5 s** is integrated as measured. The gyroscope's rate is
//!   known only at a read, so a step turns by the mean of the rates at its two
//!   reads. The rate at its end alone would lead the turn by half a step's angle:
//!   1.2° at 480 °/s read at 200 Hz. The integrator's error on a step is about
//!   (ω·dt)²/12 of the step: 2% at 1 rad/s over 0.5 s, and far less over the few
//!   milliseconds of a normal interval. The bound is where a step is still short
//!   enough for that.
//! - **A gap over 0.5 s** integrates nothing across it: the gyroscope's rate over
//!   a span that long is unknown, and a stall can be seconds. The sample re-seeds
//!   the attitude from the sensors, as the first usable sample does: the tilt from
//!   gravity, and in 9-axis the heading from the magnetometer when it is fresh and
//!   usable. In 6-axis the yaw is kept, since nothing measures it, so it is the
//!   yaw from before the gap. A client that reads slower than 2 Hz gets the best
//!   direct estimate on every read: a current tilt, and in 9-axis a current
//!   heading. The attitude changes at the gap read itself, by the difference
//!   between the old tilt and the one gravity shows. Until the next normal step,
//!   the health says it was re-seeded.
//! - **A gap whose accelerometer is unusable** (shaken, or far from 1 g) cannot
//!   seed the tilt. As the first read does for an unusable sample, that read says
//!   AGAIN and the attitude is not changed; the next usable sample is still a gap
//!   and re-seeds. "Usable" is the same test the first read uses (within 0.5 of
//!   1 g, weighted by its distance from 1 g). A sample near that edge is still
//!   accepted at full weight for the tilt, so a board shaken only lightly at the
//!   gap read gets a slightly wrong tilt until the next sample.
//! - **A failed read** takes no sample. Its time is part of the next step, so an
//!   outage under 0.5 s is integrated as one step, and a longer one is a gap.
//! - **No clock.** The clock is a required need. A backend with no host clock
//!   refuses the bind, and the refusal names the `clock` need. A board file never
//!   names it.
//!
//! The sensors' own sample stamps are not used: `accel` and `gyro` are read by
//! single `read` calls, which carry no stamp, so the read's host time is the time
//! of each sample.
//!
//! # Magnetometer
//!
//! The magnetometer's field is used only while its total is between 15 and 80 µT, the Earth's range.
//! A field outside it (a magnet or steel near the chip) is ignored for that read: the heading is then
//! the gyroscope's, the health says `magnetometer ignored: field magnitude implausible`, and the
//! magnetometer's confidence is 0. The next plausible field is used at once; there is no hysteresis.
//!
//! # Calibration
//!
//! By default this driver uses what the sensor drivers report as it is. Board files can pass
//! a magnetometer-to-IMU axis rotation (`mag_mount_*_deg`), static gyroscope zero-rate bias
//! (`gyro_bias_*`), or enable stillness gyroscope bias tracking (`auto_gyro_bias = true`) to hold
//! 6-axis yaw steady while at rest.
//!
//! 9-axis needs a magnetometer fit: the hard-iron offset (`mag_bias_*_ut`) and the soft-iron
//! matrix (`mag_soft_iron_*`), all nine, as `lemnos-mag-fit` prints them from a capture taken
//! while the board is turned through every orientation (`drivers/mag-fit`). They belong to one
//! unit, not to its kind, so they go in the unit's settings file, not its board file
//! (`docs/boards.md`, "Unit settings"). The field used is `W (m − bias)`, `W` the symmetric matrix the
//! six give. With a magnetometer wired in and no `mode`, a board with a fit runs 9-axis and one
//! without runs 6-axis; `mode = "9axis"` without a fit is refused, by the first key missing.
//!
//! # Configuration
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `sample_rate_hz` | not used | Checked (10 to 1000) and then ignored: the clock sets the time, not the rate. Kept so existing board files still bind. |
//! | `mode` | by `uses` | `"9axis"` when a magnetometer is wired in and a fit is set, else `"6axis"`. `"9axis"` refuses to bind without a magnetometer or without a fit, and `"6axis"` ignores both. A 6-axis run's yaw is relative: it starts at 0 and drifts with the gyroscope's bias. That is the mode the board chose, so the health is `Ok`. The health is `Degraded` only when the chosen mode cannot run: in 9-axis, while the magnetometer's read fails or its field is ignored. |
//! | `algorithm` | `"mahony"` | or `"madgwick"`. |
//! | `kp`, `ki` | 1.0, 0.05 | Mahony gains. |
//! | `beta` | 0.1 | Madgwick gain. |
//! | `mount_roll_deg`, `mount_pitch_deg`, `mount_yaw_deg` | 0 | Sensor to body rotation, for an IMU whose driver does not give the board's axes itself. |
//! | `mag_mount_roll_deg`, `mag_mount_pitch_deg`, `mag_mount_yaw_deg` | 0 | Magnetometer to IMU sensor rotation (9-axis). |
//! | `mag_bias_x_ut`, `mag_bias_y_ut`, `mag_bias_z_ut` | none | Magnetometer hard-iron offset in µT, subtracted before the soft iron and `mag_mount` (9-axis; part of the fit). |
//! | `mag_soft_iron_xx`, `_yy`, `_zz`, `_xy`, `_xz`, `_yz` | none | The fit's soft-iron matrix, symmetric, applied after the offset. Set all six or none; its determinant must be from 0.5 to 2 (a fit's is 1). |
//! | `gyro_bias_x`, `gyro_bias_y`, `gyro_bias_z` | 0 | Initial gyroscope zero-rate bias in rad/s (sensor frame). |
//! | `auto_gyro_bias` | `false` | Track gyroscope zero-rate bias while still to cancel 6-axis yaw drift. |
//! | `declination_deg` | 0 | Magnetic to true north (9-axis). |
//! | `dip_deg` | learned | Dip reference (9-axis). |
//!
//! # Units
//!
//! The accelerometer is m/s², the gyroscope rad/s, and the magnetometer
//! contract is tesla (the filter takes microtesla, so the field is scaled).
//! The output is roll, pitch and yaw in radians, ZYX, in the axes of its inputs. A board
//! file gives an IMU's samples in the board's frame (the IMU driver's `mount_*_deg`), so these
//! are the board's roll, pitch and yaw.
//!
//! **Not a heading source.** In 6-axis the yaw is the gyroscope summed about the board's z, from
//! 0 at bind, with no reference: it drifts with the bias, a turn across a gap is lost, and it means a turn
//! about up only while the board's z is up. A heading about up belongs to the consumer's own
//! fusion, from the IMU's stamped samples (`read_batch_stamped`), not to this driver.
//!
//! The `orientation/1` contract
//! carries only those three, so the quaternion, gravity, linear acceleration,
//! and confidences of the fusion filter are not readable through it.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod fusion;

#[cfg(test)]
mod tests;

use fusion::{Algorithm, IDENTITY3, Mode, Orientation as Filter, OrientationConfig, Quat};
use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_contract_magnetometer::Magnetometer;
use lemnos_contract_orientation::Orientation as OrientationContract;
use lemnos_core::{
    Config, ConfigError, Description, Dev, Health, HostClockHandle, Item, Key, Kind, Lifecycle,
    MethodId, Result, Status, Unit, Vector3, driver,
};

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

/// The range `sample_rate_hz` is checked against. The setting no longer sets the time step, so
/// the range only refuses nonsense values in existing board files.
const SLOWEST_SAMPLE_HZ: f64 = 10.0;
const FASTEST_SAMPLE_HZ: f64 = 1000.0;
/// Degrees to radians.
const DEG: f32 = core::f32::consts::PI / 180.0;
/// Tesla to microtesla.
const UT_PER_T: f32 = 1_000_000.0;
#[driver("orientation", provides = [OrientationContract])]
pub struct Orientation {
    #[needs]
    accel: Dev<dyn Accelerometer>,
    #[needs]
    gyro: Dev<dyn Gyroscope>,
    #[needs(optional)]
    mag: Option<Dev<dyn Magnetometer>>,
    /// The host clock the time between reads is measured on.
    #[needs]
    clock: HostClockHandle,
    filter: Filter,
    /// Whether a read has reached the sensors (so the device is not waiting for its first read).
    sampled: bool,
    /// Whether the magnetometer is read and used.
    nine_axis: bool,
    /// Whether the last read in 9-axis failed at the magnetometer: the mode the board chose
    /// cannot run until a magnetometer read succeeds again.
    mag_failed: bool,
}

/// The settings a board file gives the filter.
const KEYS: &[Key] = &[
    Key::optional("sample_rate_hz", Kind::Float),
    Key::optional("mode", Kind::Str),
    Key::optional("algorithm", Kind::Str),
    Key::optional("kp", Kind::Float),
    Key::optional("ki", Kind::Float),
    Key::optional("beta", Kind::Float),
    Key::optional("dip_deg", Kind::Float),
    Key::optional("mount_roll_deg", Kind::Float),
    Key::optional("mount_pitch_deg", Kind::Float),
    Key::optional("mount_yaw_deg", Kind::Float),
    Key::optional("mag_mount_roll_deg", Kind::Float),
    Key::optional("mag_mount_pitch_deg", Kind::Float),
    Key::optional("mag_mount_yaw_deg", Kind::Float),
    Key::optional("mag_bias_x_ut", Kind::Float),
    Key::optional("mag_bias_y_ut", Kind::Float),
    Key::optional("mag_bias_z_ut", Kind::Float),
    Key::optional("mag_soft_iron_xx", Kind::Float),
    Key::optional("mag_soft_iron_yy", Kind::Float),
    Key::optional("mag_soft_iron_zz", Kind::Float),
    Key::optional("mag_soft_iron_xy", Kind::Float),
    Key::optional("mag_soft_iron_xz", Kind::Float),
    Key::optional("mag_soft_iron_yz", Kind::Float),
    Key::optional("gyro_bias_x", Kind::Float),
    Key::optional("gyro_bias_y", Kind::Float),
    Key::optional("gyro_bias_z", Kind::Float),
    Key::optional("auto_gyro_bias", Kind::Bool),
    Key::optional("declination_deg", Kind::Float),
];

impl Lifecycle for Orientation {
    type Needs = OrientationNeeds;
    // Everything this driver does to hardware goes through its needs.
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if let Some(hz) = cfg.float("sample_rate_hz")
            && !(SLOWEST_SAMPLE_HZ..=FASTEST_SAMPLE_HZ).contains(&hz)
        {
            return Err(ConfigError::new("sample_rate_hz", "must be 10 to 1000"));
        }
        match cfg.str("mode") {
            None | Some("6axis" | "9axis") => {}
            Some(_) => return Err(ConfigError::new("mode", "must be 6axis or 9axis")),
        }
        match fit_state(cfg) {
            Fit::Partial(missing) => {
                return Err(ConfigError::new(
                    missing,
                    "a magnetometer fit sets all nine, mag_bias_*_ut and mag_soft_iron_* (lemnos-mag-fit prints them)",
                ));
            }
            Fit::Bad => {
                return Err(ConfigError::new(
                    "mag_soft_iron_xx",
                    "the soft-iron matrix's determinant must be from 0.5 to 2 (a fit's is 1)",
                ));
            }
            Fit::None(missing) if cfg.str("mode") == Some("9axis") => {
                return Err(ConfigError::new(
                    missing,
                    "9-axis needs a magnetometer fit: mag_bias_*_ut and mag_soft_iron_*, from \
                     lemnos-mag-fit, in the unit's settings ([host] unit_settings)",
                ));
            }
            Fit::None(_) | Fit::Set(_) => {}
        }
        match cfg.str("algorithm") {
            None | Some("mahony" | "madgwick") => {}
            Some(_) => return Err(ConfigError::new("algorithm", "must be mahony or madgwick")),
        }
        Ok(())
    }

    fn start(needs: OrientationNeeds, cfg: &Config<'_>) -> Result<Self> {
        let fit = match fit_state(cfg) {
            Fit::Set(fit) => Some(fit),
            Fit::None(_) => None,
            Fit::Partial(_) | Fit::Bad => return Err(Status::INVALID_ARGUMENT),
        };
        let nine_axis = match setting_text(cfg, "mode")? {
            None => needs.mag.is_some() && fit.is_some(),
            Some("6axis") => false,
            Some("9axis") => true,
            Some(_) => return Err(Status::INVALID_ARGUMENT),
        };
        if nine_axis && (needs.mag.is_none() || fit.is_none()) {
            // 9-axis needs the magnetometer the board names in `uses`, and this board's fit.
            return Err(Status::INVALID_ARGUMENT);
        }
        let filter = Filter::new(filter_config(cfg, nine_axis, fit)?);

        Ok(Self {
            accel: needs.accel,
            gyro: needs.gyro,
            mag: needs.mag,
            clock: needs.clock,
            filter,
            sampled: false,
            nine_axis,
            mag_failed: false,
        })
    }

    fn describe(&self, out: &mut Description) {
        // The angles' principal ranges: roll and yaw are atan2 results in ±π; pitch is asin-like,
        // in ±π/2 (its root is never negative).
        for (name, field, half) in [
            ("roll", "x", core::f64::consts::PI),
            ("pitch", "y", core::f64::consts::FRAC_PI_2),
            ("yaw", "z", core::f64::consts::PI),
        ] {
            out.add(
                Item::value(name, READ)
                    .unit(Unit::Radian, 0)
                    .field(field)
                    .group("attitude")
                    .real_range(-half, half),
            );
        }
    }

    fn health(&self) -> Health {
        if self.sampled && self.filter.waiting_for_accel() {
            return Health::Degraded("waiting for a usable accelerometer sample");
        }
        if self.filter.reseeded() {
            return Health::Degraded(if self.nine_axis {
                "re-seeded after a gap: tilt and heading from the sensors"
            } else {
                "re-seeded after a gap: tilt from gravity, yaw kept"
            });
        }
        // A 6-axis run is the board's choice, or a board that wires no magnetometer: its yaw is
        // relative by design (see the crate's documentation), and that is no fault.
        if self.nine_axis && self.mag_failed {
            return Health::Degraded("nine-axis: the magnetometer read failed");
        }
        let out = self.filter.output();
        // A device nobody has read yet isn't degraded.
        if self.sampled && !out.valid {
            return Health::Degraded("waiting for a usable accelerometer sample");
        }
        if out.magnetic_disturbance {
            return Health::Degraded(if self.filter.magnetic_implausible() {
                "magnetometer ignored: field magnitude implausible"
            } else {
                "magnetometer ignored: disturbed"
            });
        }
        Health::Ok
    }
}

impl OrientationContract for Orientation {
    fn read(&mut self) -> Result<Vector3> {
        // Every input is read before any state changes, so a failed read
        // leaves the filter where it was.
        let accel = self.accel.read()?;
        let gyro = self.gyro.read()?;
        let field = match (self.nine_axis, self.mag.as_mut()) {
            (true, Some(mag)) => {
                let field = mag.read();
                self.mag_failed = field.is_err();
                Some(field?)
            }
            _ => None,
        };

        // The sample's time: the host clock, read once the inputs are in hand. Microseconds.
        let t = self.clock.now_ns() / 1_000;
        let accel = [accel.x, accel.y, accel.z];
        let gyro = [gyro.x, gyro.y, gyro.z];
        if let Some(field) = field {
            let field = [field.x * UT_PER_T, field.y * UT_PER_T, field.z * UT_PER_T];
            // The magnetometer goes first, so a heading set on this sample is
            // used by it. Its dip check takes this sample's gravity and gyro.
            self.filter.update_mag_with_imu(t, field, true, gyro, accel);
        }
        self.filter.update_imu(t, gyro, accel);
        self.sampled = true;

        let out = self.filter.output();
        if !out.valid || self.filter.waiting_for_accel() {
            // The first usable accelerometer sample starts the filter, and a gap's first usable one
            // re-seeds it; until then there is no tilt to report.
            return Err(Status::AGAIN);
        }
        Ok(Vector3 {
            x: out.roll,
            y: out.pitch,
            z: out.yaw,
        })
    }
}

/// The text of a string setting, or `None` when it is not set.
fn setting_text<'a>(cfg: &Config<'a>, key: &str) -> Result<Option<&'a str>> {
    match cfg.get(key) {
        None => Ok(None),
        Some(_) => cfg.str(key).map(Some).ok_or(Status::INVALID_ARGUMENT),
    }
}

/// A number setting, or `default` when it is not set.
fn number(cfg: &Config<'_>, key: &str, default: f32) -> Result<f32> {
    match cfg.get(key) {
        None => Ok(default),
        Some(_) => cfg
            .float(key)
            .map(|v| v as f32)
            .ok_or(Status::INVALID_ARGUMENT),
    }
}

/// A boolean setting, or `default` when it is not set.
fn flag(cfg: &Config<'_>, key: &str, default: bool) -> Result<bool> {
    match cfg.get(key) {
        None => Ok(default),
        Some(_) => cfg.bool(key).ok_or(Status::INVALID_ARGUMENT),
    }
}

/// The fit's keys: the offset, then the soft iron.
const FIT_KEYS: [&str; 9] = [
    "mag_bias_x_ut",
    "mag_bias_y_ut",
    "mag_bias_z_ut",
    "mag_soft_iron_xx",
    "mag_soft_iron_yy",
    "mag_soft_iron_zz",
    "mag_soft_iron_xy",
    "mag_soft_iron_xz",
    "mag_soft_iron_yz",
];

/// A magnetometer fit, as the filter takes it.
#[derive(Clone, Copy)]
struct MagFit {
    bias_ut: [f32; 3],
    soft_iron: [[f32; 3]; 3],
}

/// What the configuration holds of a fit.
enum Fit {
    /// All nine keys, and a matrix that can be one.
    Set(MagFit),
    /// None of the soft iron: the first of the nine missing.
    None(&'static str),
    /// Some of the soft iron but not all nine: the first missing.
    Partial(&'static str),
    /// All six, but no fit's matrix: its determinant is far from 1, or a value is not a number.
    Bad,
}

fn fit_state(cfg: &Config<'_>) -> Fit {
    let value = |key| cfg.float(key).map(|v| v as f32);
    let soft = &FIT_KEYS[3..];
    let set = soft.iter().filter(|k| cfg.get(k).is_some()).count();
    if let Some(missing) = FIT_KEYS.iter().find(|k| cfg.get(k).is_none()) {
        // With none of the soft iron it is no fit; with some, half of one.
        return if set == 0 {
            Fit::None(missing)
        } else {
            Fit::Partial(missing)
        };
    }
    let mut v = [0.0f32; 9];
    for (slot, key) in v.iter_mut().zip(FIT_KEYS) {
        match value(key) {
            Some(x) if x.is_finite() => *slot = x,
            _ => return Fit::Bad,
        }
    }
    let m = [[v[3], v[6], v[7]], [v[6], v[4], v[8]], [v[7], v[8], v[5]]];
    let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
    if !(0.5..=2.0).contains(&det) {
        return Fit::Bad;
    }
    Fit::Set(MagFit {
        bias_ut: [v[0], v[1], v[2]],
        soft_iron: m,
    })
}

/// The filter's settings from the configuration.
fn filter_config(
    cfg: &Config<'_>,
    nine_axis: bool,
    fit: Option<MagFit>,
) -> Result<OrientationConfig> {
    // The names are checked by `check_config`; this is the match over them.
    let algorithm = match setting_text(cfg, "algorithm")?.unwrap_or("mahony") {
        "mahony" => Algorithm::Mahony,
        "madgwick" => Algorithm::Madgwick,
        _ => return Err(Status::INVALID_ARGUMENT),
    };
    let dip_rad = match cfg.get("dip_deg") {
        None => None,
        Some(_) => Some(number(cfg, "dip_deg", 0.0)? * DEG),
    };
    Ok(OrientationConfig {
        algorithm,
        mode: if nine_axis {
            Mode::NineAxis
        } else {
            Mode::SixAxis
        },
        kp: number(cfg, "kp", 1.0)?,
        ki: number(cfg, "ki", 0.05)?,
        beta: number(cfg, "beta", 0.1)?,
        mount: Quat::from_euler_deg(
            number(cfg, "mount_roll_deg", 0.0)?,
            number(cfg, "mount_pitch_deg", 0.0)?,
            number(cfg, "mount_yaw_deg", 0.0)?,
        ),
        declination_rad: number(cfg, "declination_deg", 0.0)? * DEG,
        dip_rad,
        mag_mount: Quat::from_euler_deg(
            number(cfg, "mag_mount_roll_deg", 0.0)?,
            number(cfg, "mag_mount_pitch_deg", 0.0)?,
            number(cfg, "mag_mount_yaw_deg", 0.0)?,
        ),
        mag_bias_ut: fit.map_or([0.0; 3], |f| f.bias_ut),
        mag_soft_iron: fit.map_or(IDENTITY3, |f| f.soft_iron),
        gyro_bias: [
            number(cfg, "gyro_bias_x", 0.0)?,
            number(cfg, "gyro_bias_y", 0.0)?,
            number(cfg, "gyro_bias_z", 0.0)?,
        ],
        auto_gyro_bias: flag(cfg, "auto_gyro_bias", false)?,
    })
}
