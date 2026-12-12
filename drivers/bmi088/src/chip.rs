//! The BMI088's registers, settings, temperature sensor and FIFO frames, plus SI and
//! zero-float fixed-point conversions. The chip is two dies on one bus, the accelerometer and
//! the gyroscope, each at its own 7-bit address. Both the `lemnosd` daemon driver in `lib.rs`
//! and the standalone `#![no_std]` microcontroller driver [`Bmi088I2c`] share this module.

use core::f32::consts::PI;
use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
#[cfg(feature = "async")]
pub use lemnos_contract_imu::AsyncImu6Dof;
pub use lemnos_contract_imu::{Imu6Dof, ImuFixedSample};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
use lemnos_core::{Status, Vector3, status_of};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;
use lemnos_hal::register::{AddressWidth, I2cRegisters, RegisterBus, RegisterError};
use lemnos_hal::{ErrorKind, HalError};

/// Standard gravity, for converting g to m/s².
const STANDARD_GRAVITY: f32 = 9.806_65;

/// The value of each die's chip ID register.
const ACCEL_CHIP_ID: u8 = 0x1e;
const GYRO_CHIP_ID: u8 = 0x0f;
/// Written to a die's soft-reset register.
const SOFT_RESET: u8 = 0xb6;

const ACC_CHIP_ID: u16 = 0x00;
const ACC_DATA: u16 = 0x12;
/// The accelerometer's sensor time: three bytes, little-endian, one tick per 39.0625 us, wrapping at
/// 2^24. The chip's own clock, which its samples are taken on.
const ACC_SENSORTIME: u16 = 0x18;
/// Die temperature sensor (`TEMP_MSB` at `0x22`, `TEMP_LSB` at `0x23`; 11-bit signed, 0.125 °C/LSB + 23 °C).
pub const ACC_TEMP_MSB: u16 = 0x22;
const ACC_FIFO_LENGTH_0: u16 = 0x24;
const ACC_FIFO_DATA: u16 = 0x26;
const ACC_CONF: u16 = 0x40;
const ACC_RANGE: u16 = 0x41;
const ACC_FIFO_DOWNS: u16 = 0x45;
const ACC_FIFO_CONFIG_0: u16 = 0x48;
const ACC_FIFO_CONFIG_1: u16 = 0x49;
const ACC_PWR_CONF: u16 = 0x7c;
const ACC_PWR_CTRL: u16 = 0x7d;
const ACC_SOFTRESET: u16 = 0x7e;

const GYR_CHIP_ID: u16 = 0x00;
const GYR_DATA: u16 = 0x02;
const GYR_FIFO_STATUS: u16 = 0x0e;
const GYR_RANGE: u16 = 0x0f;
const GYR_BANDWIDTH: u16 = 0x10;
const GYR_LPM1: u16 = 0x11;
const GYR_SOFTRESET: u16 = 0x14;
const GYR_FIFO_CONFIG_0: u16 = 0x3d;
const GYR_FIFO_CONFIG_1: u16 = 0x3e;
const GYR_FIFO_DATA: u16 = 0x3f;

/// Gyroscope FIFO capacity, in frames: a fill this high has overflowed.
pub(crate) const GYRO_FIFO_FRAMES: usize = 100;

/// The accelerometer FIFO's capacity, bytes. A length the chip reports above it is clamped.
pub(crate) const ACC_FIFO_BYTES: usize = 1024;
/// The accelerometer FIFO's capacity, in data frames.
pub(crate) const ACC_FIFO_FRAMES: usize = ACC_FIFO_BYTES / ACCEL_FRAME;

const ACCEL_FRAME: usize = 7;
const GYRO_FRAME: usize = 6;
/// The accelerometer frame header: the top six bits are the signature, the
/// bottom two are the INT tags, which are ignored.
const HEADER_MASK: u8 = 0xfc;
/// Data frame: header, then X, Y, Z.
const HEADER_DATA: u8 = 0x84;
/// Skip frame (the FIFO overflowed): header, then the number of frames lost.
const HEADER_SKIP: u8 = 0x40;
/// Sensor time frame, written when a read finds the FIFO empty: header, then 3
/// bytes. Not a sample.
const HEADER_TIME: u8 = 0x44;
/// Configuration change: header, then one byte. Not a sample.
const HEADER_CONFIG: u8 = 0x48;
/// Sample drop: header, then one byte. Not a sample.
const HEADER_DROP: u8 = 0x50;

/// Bytes of accelerometer FIFO read per burst. A frame can straddle two bursts:
/// the bytes of a frame cut short are carried into the next burst. Each burst is one
/// transfer, and on a bus where a transfer costs a wake-up (the PIO bus does) the count
/// matters more than the bytes: 32 frames is a drain of 800 Hz's half FIFO in three.
pub(crate) const ACCEL_CHUNK: usize = 32 * ACCEL_FRAME;
/// Gyroscope frames read per burst: a drain of 1000 Hz's half FIFO in two.
pub(crate) const GYRO_CHUNK_FRAMES: usize = 32;

/// Which die.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Accel,
    Gyro,
}

impl Kind {
    fn id_register(self) -> u16 {
        match self {
            Self::Accel => ACC_CHIP_ID,
            Self::Gyro => GYR_CHIP_ID,
        }
    }

    fn expected_id(self) -> u8 {
        match self {
            Self::Accel => ACCEL_CHIP_ID,
            Self::Gyro => GYRO_CHIP_ID,
        }
    }

    fn reset_register(self) -> u16 {
        match self {
            Self::Accel => ACC_SOFTRESET,
            Self::Gyro => GYR_SOFTRESET,
        }
    }

    fn data_register(self) -> u16 {
        match self {
            Self::Accel => ACC_DATA,
            Self::Gyro => GYR_DATA,
        }
    }
}

/// A die's range and rate as register values, the scale of one count, and the
/// nominal sample period.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Setting {
    range: u8,
    rate: u8,
    /// SI units per count: m/s² for the accelerometer, rad/s for the gyroscope.
    pub(crate) scale: f32,
    /// The nominal time between samples, ns.
    pub(crate) period_ns: u64,
}

impl Setting {
    /// The full scale of one axis, in base units (m/s² or rad/s): the signed 16-bit count's span,
    /// `32768` counts of `scale`.
    pub(crate) fn full_scale(&self) -> f64 {
        f64::from(self.scale) * 32_768.0
    }

    /// One count, in base units.
    pub(crate) fn step(&self) -> f64 {
        f64::from(self.scale)
    }
}

/// The accelerometer's full scale (`range_g`: 3, 6, 12 or 24) and output data
/// rate (`rate_hz`: 12.5 to 1600). `None` for any other value.
pub(crate) fn accel_setting(range_g: i64, rate_hz: f64) -> Option<Setting> {
    let (range, full_scale_g) = match range_g {
        3 => (0x00, 3.0),
        6 => (0x01, 6.0),
        12 => (0x02, 12.0),
        24 => (0x03, 24.0),
        _ => return None,
    };
    // Tenths of a hertz, so 12.5 is exact.
    let tenths = (rate_hz * 10.0 + 0.5) as i64;
    let rate = match tenths {
        125 => 0x05,
        250 => 0x06,
        500 => 0x07,
        1_000 => 0x08,
        2_000 => 0x09,
        4_000 => 0x0a,
        8_000 => 0x0b,
        16_000 => 0x0c,
        _ => return None,
    };
    Some(Setting {
        // Normal bandwidth (0xA) in bits 7-4, the rate code in bits 3-0.
        range,
        rate: 0xa0 | rate,
        scale: full_scale_g * STANDARD_GRAVITY / 32_768.0,
        // 10 s in tenths of a hertz: exact for every rate above.
        period_ns: 10_000_000_000 / tenths as u64,
    })
}

/// The gyroscope's full scale (`range_dps`: 125, 250, 500, 1000 or 2000) and
/// output data rate (`rate_hz`: 100, 200, 400, 1000 or 2000), each with the
/// filter bandwidth that goes with it. `None` for any other value.
pub(crate) fn gyro_setting(range_dps: i64, rate_hz: i64) -> Option<Setting> {
    let (range, full_scale_dps) = match range_dps {
        125 => (0x04, 125.0),
        250 => (0x03, 250.0),
        500 => (0x02, 500.0),
        1_000 => (0x01, 1_000.0),
        2_000 => (0x00, 2_000.0),
        _ => return None,
    };
    let rate = match rate_hz {
        100 => 0x05,
        200 => 0x04,
        400 => 0x03,
        1_000 => 0x02,
        2_000 => 0x00,
        _ => return None,
    };
    Some(Setting {
        range,
        rate,
        scale: full_scale_dps / 32_768.0 * PI / 180.0,
        period_ns: 1_000_000_000 / rate_hz as u64,
    })
}

/// Why a die operation failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The chip ID is not this die's.
    WrongChip,
    /// A transfer failed, or a verified write read back a different value.
    Register(RegisterError<ErrorKind>),
}

impl Failure {
    pub fn status(&self) -> Status {
        match self {
            Self::WrongChip => Status::NOT_SUPPORTED,
            Self::Register(error) => status_of(error.kind()),
        }
    }
}

impl<E: core::fmt::Debug> From<RegisterError<E>> for Failure {
    fn from(error: RegisterError<E>) -> Self {
        let erased = match error {
            RegisterError::Bus { kind, .. } => RegisterError::bus(kind, kind),
            RegisterError::InvalidWidth(w) => RegisterError::InvalidWidth(w),
            RegisterError::ValueTooWide { value, bytes } => {
                RegisterError::ValueTooWide { value, bytes }
            }
            RegisterError::AddressTooWide(addr) => RegisterError::AddressTooWide(addr),
            RegisterError::TooLong(len) => RegisterError::TooLong(len),
            RegisterError::Mismatch {
                address,
                wrote,
                read,
            } => RegisterError::Mismatch {
                address,
                wrote,
                read,
            },
            other => RegisterError::bus(other.kind(), other.kind()),
        };
        Self::Register(erased)
    }
}

pub type Step<T> = Result<T, Failure>;

fn bus_regs<B: I2c>(bus: &mut B, address: u8) -> I2cRegisters<&mut B> {
    I2cRegisters::new(bus, address, AddressWidth::Bits8)
}

/// Verifies the chip ID of `kind` at `address`.
pub(crate) fn check_id<B: I2c>(bus: &mut B, address: u8, kind: Kind) -> Step<()> {
    let found = bus_regs(bus, address).read8(kind.id_register())?;
    if found == kind.expected_id() {
        Ok(())
    } else {
        Err(Failure::WrongChip)
    }
}

/// What the bind's one ID read found (see [`probe`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    /// The die answers with its own ID.
    Found,
    /// The die answers with another ID: the one it read, and the one expected.
    Wrong { found: u8, expected: u8 },
    /// The die did not acknowledge its address (or did not answer): nothing is there.
    Absent,
    /// Another bus fault.
    Fault(ErrorKind),
}

/// Reads the chip ID of `kind` at `address` once, and writes nothing. A die that does not
/// acknowledge its address is absent; one that answers another ID is wrong.
pub(crate) fn probe<B: I2c>(bus: &mut B, address: u8, kind: Kind) -> Probe {
    match bus_regs(bus, address).read8(kind.id_register()) {
        Ok(found) if found == kind.expected_id() => Probe::Found,
        Ok(found) => Probe::Wrong {
            found,
            expected: kind.expected_id(),
        },
        Err(error) => match error.kind() {
            ErrorKind::Nack | ErrorKind::Timeout => Probe::Absent,
            kind => Probe::Fault(kind),
        },
    }
}

/// Soft-resets a die. The die resets as it takes the byte, so it may not
/// acknowledge it: the result is ignored, and the chip ID is checked after.
pub(crate) fn soft_reset<B: I2c>(bus: &mut B, address: u8, kind: Kind) {
    let _ = bus_regs(bus, address).write8(kind.reset_register(), SOFT_RESET);
}

/// Takes the accelerometer out of its power-on suspend mode (active mode).
pub(crate) fn accel_power_config<B: I2c>(bus: &mut B, address: u8) -> Step<()> {
    bus_regs(bus, address).write8(ACC_PWR_CONF, 0x00)?;
    Ok(())
}

/// Turns the accelerometer on.
pub(crate) fn accel_power_control<B: I2c>(bus: &mut B, address: u8) -> Step<()> {
    bus_regs(bus, address).write8(ACC_PWR_CTRL, 0x04)?;
    Ok(())
}

/// Writes `value` to `address` and reads it back, comparing the bits in `mask`.
/// Other bits are the chip's to define (reserved, or read-only status), so they
/// are not compared. A mismatch means the chip did not take the write yet.
pub(crate) fn write_checked<B: RegisterBus>(
    regs: &mut B,
    address: u16,
    value: u8,
    mask: u8,
) -> Step<()> {
    regs.write8(address, value)?;
    let read = regs.read8(address)?;
    if read & mask == value & mask {
        Ok(())
    } else {
        Err(Failure::Register(RegisterError::Mismatch {
            address,
            wrote: u32::from(value),
            read: u32::from(read),
        }))
    }
}

/// Writes a die's range and rate, each read back, and, with `fifo`, starts its
/// FIFO in stream mode: every frame is kept until read, and the newest are kept
/// when the FIFO fills. The accelerometer keeps every sample at its output rate
/// (no down-sampling). A readback mismatch means the chip is not ready to take
/// settings yet, so the step is retried.
pub(crate) fn configure<B: I2c>(
    bus: &mut B,
    address: u8,
    kind: Kind,
    setting: Setting,
    fifo: bool,
) -> Step<()> {
    let mut regs = bus_regs(bus, address);
    match kind {
        Kind::Accel => {
            // Range is bits 1-0; the rate code is bits 3-0 (bits 7-4 are the
            // bandwidth and reserved bits).
            write_checked(&mut regs, ACC_RANGE, setting.range, 0x03)?;
            write_checked(&mut regs, ACC_CONF, setting.rate, 0x0f)?;
            if fifo {
                regs.write8(ACC_FIFO_DOWNS, 0x80)?;
                regs.write8(ACC_FIFO_CONFIG_0, 0x02)?;
                regs.write8(ACC_FIFO_CONFIG_1, 0x50)?;
            }
        }
        Kind::Gyro => {
            regs.write8(GYR_LPM1, 0x00)?;
            write_checked(&mut regs, GYR_RANGE, setting.range, 0x07)?;
            write_checked(&mut regs, GYR_BANDWIDTH, setting.rate, 0x07)?;
            if fifo {
                regs.write8(GYR_FIFO_CONFIG_0, 0x00)?;
                regs.write8(GYR_FIFO_CONFIG_1, 0x80)?;
            }
        }
    }
    Ok(())
}

/// The die's latest sample, read straight from its data registers.
pub(crate) fn read_axes<B: I2c>(bus: &mut B, address: u8, kind: Kind) -> Step<[i16; 3]> {
    let mut bytes = [0u8; 6];
    bus_regs(bus, address).read_burst(kind.data_register(), &mut bytes)?;
    Ok(axes(&bytes))
}

/// Reads the accelerometer's sensor time, in ticks of 39.0625 us (24 bits).
pub(crate) fn accel_sensortime<B: I2c>(bus: &mut B, address: u8) -> Step<u32> {
    let mut raw = [0u8; 3];
    bus_regs(bus, address).read_burst(ACC_SENSORTIME, &mut raw)?;
    Ok(u32::from(raw[0]) | (u32::from(raw[1]) << 8) | (u32::from(raw[2]) << 16))
}

/// The accelerometer FIFO's fill, in bytes, at most the FIFO's capacity. The
/// count is 14 bits and an empty FIFO reads 0x8000; a count the FIFO cannot
/// hold is clamped to what it can.
pub(crate) fn accel_fifo_bytes<B: I2c>(bus: &mut B, address: u8) -> Step<usize> {
    let mut length = [0u8; 2];
    bus_regs(bus, address).read_burst(ACC_FIFO_LENGTH_0, &mut length)?;
    let bytes = usize::from(length[0]) | (usize::from(length[1] & 0x3f) << 8);
    Ok(bytes.min(ACC_FIFO_BYTES))
}

/// One thing the accelerometer FIFO held, oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Frame {
    /// A data frame: one sample.
    Sample([i16; 3]),
    /// A skip frame: the FIFO overflowed and this many frames were dropped
    /// before the frames after it.
    Skipped(u32),
}

/// Reads all `bytes` of the accelerometer FIFO, oldest first, handing each
/// frame to `each`. A frame that straddles two bursts is carried into the next.
pub(crate) fn drain_accel<B: I2c>(
    bus: &mut B,
    address: u8,
    bytes: usize,
    each: &mut impl FnMut(Frame),
) -> Step<()> {
    // Up to one burst plus the carried bytes of a frame cut short (at most 6).
    let mut buf = [0u8; ACCEL_CHUNK + ACCEL_FRAME];
    let mut carried = 0;
    let mut left = bytes;
    while left > 0 {
        let n = left.min(ACCEL_CHUNK);
        let end = carried + n;
        bus_regs(bus, address).read_burst(ACC_FIFO_DATA, &mut buf[carried..end])?;
        let used = scan_accel(&buf[..end], each);
        buf.copy_within(used..end, 0);
        carried = end - used;
        left -= n;
    }
    Ok(())
}

/// Walks accelerometer FIFO bytes, oldest first, handing data frames and skip
/// frames to `each`; time, configuration and drop frames are stepped over.
/// Returns the bytes used; a frame cut short at the end is left for the caller
/// to carry.
pub(crate) fn scan_accel(bytes: &[u8], each: &mut impl FnMut(Frame)) -> usize {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] & HEADER_MASK {
            HEADER_DATA => {
                let end = i + ACCEL_FRAME;
                if end > bytes.len() {
                    break;
                }
                each(Frame::Sample(axes(&bytes[i + 1..end])));
                i = end;
            }
            HEADER_SKIP => {
                let Some(&count) = bytes.get(i + 1) else {
                    break;
                };
                each(Frame::Skipped(u32::from(count)));
                i += 2;
            }
            HEADER_TIME => {
                if i + 4 > bytes.len() {
                    break;
                }
                i += 4;
            }
            HEADER_CONFIG | HEADER_DROP => {
                if i + 2 > bytes.len() {
                    break;
                }
                i += 2;
            }
            // Not a frame header: step over it.
            _ => i += 1,
        }
    }
    i
}

/// The gyroscope FIFO's fill, in frames, at most the FIFO's capacity (the
/// register's top bit is not a count).
pub(crate) fn gyro_fifo_frames<B: I2c>(bus: &mut B, address: u8) -> Step<usize> {
    let status = bus_regs(bus, address).read8(GYR_FIFO_STATUS)?;
    Ok(usize::from(status & 0x7f).min(GYRO_FIFO_FRAMES))
}

/// Reads `frames` gyroscope frames, oldest first, handing each to `each`.
pub(crate) fn drain_gyro<B: I2c>(
    bus: &mut B,
    address: u8,
    frames: usize,
    each: &mut impl FnMut([i16; 3]),
) -> Step<()> {
    let mut buf = [0u8; GYRO_CHUNK_FRAMES * GYRO_FRAME];
    let mut left = frames;
    while left > 0 {
        let n = left.min(GYRO_CHUNK_FRAMES);
        let bytes = n * GYRO_FRAME;
        bus_regs(bus, address).read_burst(GYR_FIFO_DATA, &mut buf[..bytes])?;
        let (frames, _) = buf[..bytes].as_chunks::<GYRO_FRAME>();
        for frame in frames {
            each(axes(frame));
        }
        left -= n;
    }
    Ok(())
}

/// Three little-endian 16-bit counts from six bytes.
fn axes(bytes: &[u8]) -> [i16; 3] {
    let le = |at: usize| i16::from_le_bytes([bytes[at], bytes[at + 1]]);
    [le(0), le(2), le(4)]
}

/// Counts times SI units per count.
pub(crate) fn to_vector(raw: [i16; 3], scale: f32) -> Vector3 {
    Vector3 {
        x: f32::from(raw[0]) * scale,
        y: f32::from(raw[1]) * scale,
        z: f32::from(raw[2]) * scale,
    }
}

/// Default 7-bit I2C address of the BMI088 accelerometer die (`SDO1` low).
pub const DEFAULT_ACCEL_ADDRESS: u8 = 0x18;
/// Default 7-bit I2C address of the BMI088 gyroscope die (`SDO2` low).
pub const DEFAULT_GYRO_ADDRESS: u8 = 0x68;

/// Datasheet settle delays (milliseconds).
const ACCEL_RESET_WAIT_MS: u32 = 1;
const ACCEL_SUSPEND_WAIT_MS: u32 = 1;
const ACCEL_POWER_ON_WAIT_MS: u32 = 5;
const GYRO_RESET_WAIT_MS: u32 = 30;

/// BMI088 accelerometer full-scale range (`ACC_RANGE`, `0x41`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AccelRange {
    /// ±3 g.
    G3 = 0x00,
    /// ±6 g (default).
    #[default]
    G6 = 0x01,
    /// ±12 g.
    G12 = 0x02,
    /// ±24 g.
    G24 = 0x03,
}

impl AccelRange {
    /// Full-scale range in whole `g` (`3`, `6`, `12`, or `24`).
    pub const fn full_scale_g(self) -> i32 {
        match self {
            Self::G3 => 3,
            Self::G6 => 6,
            Self::G12 => 12,
            Self::G24 => 24,
        }
    }

    /// SI conversion scale in m/s² per LSB.
    pub const fn scale_mps2(self) -> f32 {
        self.full_scale_g() as f32 * STANDARD_GRAVITY / 32_768.0
    }
}

/// BMI088 accelerometer output data rate (`ACC_CONF`, `0x40`, normal bandwidth `0xA0 | code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AccelRate {
    Hz12_5 = 0xA5,
    Hz25 = 0xA6,
    Hz50 = 0xA7,
    #[default]
    Hz100 = 0xA8,
    Hz200 = 0xA9,
    Hz400 = 0xAA,
    Hz800 = 0xAB,
    Hz1600 = 0xAC,
}

/// BMI088 gyroscope full-scale range (`GYR_RANGE`, `0x0F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum GyroRange {
    /// ±2000 deg/s (default).
    #[default]
    Dps2000 = 0x00,
    /// ±1000 deg/s.
    Dps1000 = 0x01,
    /// ±500 deg/s.
    Dps500 = 0x02,
    /// ±250 deg/s.
    Dps250 = 0x03,
    /// ±125 deg/s.
    Dps125 = 0x04,
}

impl GyroRange {
    /// Full-scale range in whole deg/s (`125`, `250`, `500`, `1000`, or `2000`).
    pub const fn full_scale_dps(self) -> i32 {
        match self {
            Self::Dps2000 => 2_000,
            Self::Dps1000 => 1_000,
            Self::Dps500 => 500,
            Self::Dps250 => 250,
            Self::Dps125 => 125,
        }
    }

    /// SI conversion scale in rad/s per LSB.
    pub const fn scale_rads(self) -> f32 {
        self.full_scale_dps() as f32 / 32_768.0 * PI / 180.0
    }
}

/// BMI088 gyroscope output data rate and paired filter bandwidth (`GYR_BANDWIDTH`, `0x10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum GyroRate {
    #[default]
    Hz2000 = 0x00,
    Hz1000 = 0x02,
    Hz400 = 0x03,
    Hz200 = 0x04,
    Hz100 = 0x05,
}

/// Configuration for a standalone [`Bmi088I2c`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImuConfig {
    /// 7-bit I2C address of the accelerometer die (`0x18` or `0x19`).
    pub accel_address: u8,
    /// 7-bit I2C address of the gyroscope die (`0x68` or `0x69`).
    pub gyro_address: u8,
    /// Accelerometer full-scale range.
    pub accel_range: AccelRange,
    /// Accelerometer output data rate.
    pub accel_rate: AccelRate,
    /// Gyroscope full-scale range.
    pub gyro_range: GyroRange,
    /// Gyroscope output data rate.
    pub gyro_rate: GyroRate,
}

impl Default for ImuConfig {
    fn default() -> Self {
        Self {
            accel_address: DEFAULT_ACCEL_ADDRESS,
            gyro_address: DEFAULT_GYRO_ADDRESS,
            accel_range: AccelRange::G6,
            accel_rate: AccelRate::Hz100,
            gyro_range: GyroRange::Dps2000,
            gyro_rate: GyroRate::Hz2000,
        }
    }
}

/// One coherent 6-axis + die-temperature reading in pure integer fixed-point units (zero float
/// codegen on soft-float targets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FixedSample {
    /// Linear acceleration `[x, y, z]` in milli-g (`1000` = `1.000 g`).
    pub accel_mg: [i32; 3],
    /// Angular rate `[x, y, z]` in milli-degrees per second (`1000` = `1.000 deg/s`).
    pub gyro_mdps: [i32; 3],
    /// Internal die temperature in tenths of a degree Celsius (`230` = `23.0 °C`).
    pub temp_c_x10: i16,
}

const fn round_div_i64(num: i64, den: i64) -> i64 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

/// Decodes BMI088 `TEMP_MSB` (`0x22`) and `TEMP_LSB` (`0x23`) into hundredths of a degree
/// Celsius (`°C * 100`, pure integer math per Bosch BMI088 datasheet section 5.3.7:
/// `T = raw_i11 * 0.125 + 23.0`).
pub const fn decode_temp_c_x100(msb: u8, lsb: u8) -> i16 {
    let raw_u11 = ((msb as u16) << 3) | ((lsb as u16) >> 5);
    let raw_i11: i32 = if raw_u11 > 1023 {
        raw_u11 as i32 - 2048
    } else {
        raw_u11 as i32
    };
    (2300 + round_div_i64(raw_i11 as i64 * 100, 8)) as i16
}

/// Decodes BMI088 `TEMP_MSB` (`0x22`) and `TEMP_LSB` (`0x23`) into tenths of a degree Celsius
/// (`°C * 10`, pure integer math per Bosch BMI088 datasheet section 5.3.7:
/// `T = raw_i11 * 0.125 + 23.0`).
pub const fn decode_temp_c_x10(msb: u8, lsb: u8) -> i16 {
    let raw_u11 = ((msb as u16) << 3) | ((lsb as u16) >> 5);
    let raw_i11: i32 = if raw_u11 > 1023 {
        raw_u11 as i32 - 2048
    } else {
        raw_u11 as i32
    };
    (230 + round_div_i64(raw_i11 as i64 * 10, 8)) as i16
}

/// Converts raw accelerometer counts to milli-g (`mg`) using pure integer rounding.
pub const fn scale_accel_mg(raw: [i16; 3], range: AccelRange) -> [i32; 3] {
    let mul = range.full_scale_g() as i64 * 1_000;
    [
        round_div_i64(raw[0] as i64 * mul, 32_768) as i32,
        round_div_i64(raw[1] as i64 * mul, 32_768) as i32,
        round_div_i64(raw[2] as i64 * mul, 32_768) as i32,
    ]
}

/// Converts raw gyroscope counts to milli-degrees per second (`mdps`) using pure integer rounding.
pub const fn scale_gyro_mdps(raw: [i16; 3], range: GyroRange) -> [i32; 3] {
    let mul = range.full_scale_dps() as i64 * 1_000;
    [
        round_div_i64(raw[0] as i64 * mul, 32_768) as i32,
        round_div_i64(raw[1] as i64 * mul, 32_768) as i32,
        round_div_i64(raw[2] as i64 * mul, 32_768) as i32,
    ]
}

/// Decodes BMI088 `TEMP_MSB` (`0x22`) and `TEMP_LSB` (`0x23`) into degrees Celsius:
/// `T = raw_i11 * 0.125 + 23.0` (Bosch BMI088 datasheet section 5.3.7), exact in an `f32`.
pub fn decode_temp_c(msb: u8, lsb: u8) -> f32 {
    let raw_u11 = (u16::from(msb) << 3) | (u16::from(lsb) >> 5);
    let raw_i11 = if raw_u11 > 1023 {
        i32::from(raw_u11) - 2048
    } else {
        i32::from(raw_u11)
    };
    raw_i11 as f32 * 0.125 + 23.0
}

/// Reads the die temperature, in °C, from the accelerometer die (`0x22..=0x23`): one transfer.
pub fn read_temp_c<B: I2c>(bus: &mut B, accel_address: u8) -> Step<f32> {
    let mut raw = [0u8; 2];
    bus_regs(bus, accel_address).read_burst(ACC_TEMP_MSB, &mut raw)?;
    Ok(decode_temp_c(raw[0], raw[1]))
}

/// Reads the BMI088 die temperature from the accelerometer die (`0x22..=0x23`) in tenths of °C.
pub fn read_temp_c_x10<B: I2c>(bus: &mut B, accel_address: u8) -> Step<i16> {
    let mut raw = [0u8; 2];
    bus_regs(bus, accel_address).read_burst(ACC_TEMP_MSB, &mut raw)?;
    Ok(decode_temp_c_x10(raw[0], raw[1]))
}

/// Standalone `#![no_std]` BMI088 driver owning an `embedded-hal` I2C bus (blocking or async).
///
/// Shares the exact register map, readback verification, and decoding logic with the `lemnosd`
/// daemon driver in the crate root.
#[derive(Debug)]
pub struct Bmi088I2c<B> {
    bus: B,
    config: ImuConfig,
    /// The unit's calibrations, which [`Accelerometer`] and [`Gyroscope`] readings go through.
    accel_cal: Option<lemnos_axis_cal::Correction>,
    gyro_cal: Option<lemnos_axis_cal::Correction>,
}

impl<B> Bmi088I2c<B> {
    /// Creates a driver on `bus` with `config` without touching hardware yet.
    pub fn new(bus: B, config: ImuConfig) -> Step<Self> {
        let valid = |a: u8| (0x08..=0x77).contains(&a);
        if !valid(config.accel_address) || !valid(config.gyro_address) {
            return Err(Failure::Register(RegisterError::bus(
                ErrorKind::InvalidInput,
                ErrorKind::InvalidInput,
            )));
        }
        Ok(Self {
            bus,
            config,
            accel_cal: None,
            gyro_cal: None,
        })
    }

    /// Active IMU configuration.
    pub const fn config(&self) -> ImuConfig {
        self.config
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> B {
        self.bus
    }

    fn accel_setting(&self) -> Setting {
        Setting {
            range: self.config.accel_range as u8,
            rate: self.config.accel_rate as u8,
            scale: self.config.accel_range.scale_mps2(),
            period_ns: 0,
        }
    }

    fn gyro_setting(&self) -> Setting {
        Setting {
            range: self.config.gyro_range as u8,
            rate: self.config.gyro_rate as u8,
            scale: self.config.gyro_range.scale_rads(),
            period_ns: 0,
        }
    }
}

impl<B: I2c> Bmi088I2c<B> {
    /// Soft-resets, probes chip IDs (`0x1E` accel, `0x0F` gyro), powers up the accelerometer,
    /// and writes + verifies both dies' range and ODR registers per Bosch datasheet timings.
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Step<()> {
        let accel_setting = self.accel_setting();
        let gyro_setting = self.gyro_setting();

        soft_reset(&mut self.bus, self.config.accel_address, Kind::Accel);
        delay.delay_ms(ACCEL_RESET_WAIT_MS);
        check_id(&mut self.bus, self.config.accel_address, Kind::Accel)?;
        accel_power_config(&mut self.bus, self.config.accel_address)?;
        delay.delay_ms(ACCEL_SUSPEND_WAIT_MS);
        accel_power_control(&mut self.bus, self.config.accel_address)?;
        delay.delay_ms(ACCEL_POWER_ON_WAIT_MS);
        configure(
            &mut self.bus,
            self.config.accel_address,
            Kind::Accel,
            accel_setting,
            false,
        )?;

        soft_reset(&mut self.bus, self.config.gyro_address, Kind::Gyro);
        delay.delay_ms(GYRO_RESET_WAIT_MS);
        check_id(&mut self.bus, self.config.gyro_address, Kind::Gyro)?;
        configure(
            &mut self.bus,
            self.config.gyro_address,
            Kind::Gyro,
            gyro_setting,
            false,
        )
    }

    /// Reads raw signed 16-bit accelerometer `[x, y, z]` counts.
    pub fn read_accel_raw(&mut self) -> Step<[i16; 3]> {
        read_axes(&mut self.bus, self.config.accel_address, Kind::Accel)
    }

    /// Reads raw signed 16-bit gyroscope `[x, y, z]` counts.
    pub fn read_gyro_raw(&mut self) -> Step<[i16; 3]> {
        read_axes(&mut self.bus, self.config.gyro_address, Kind::Gyro)
    }

    /// Reads internal die temperature in tenths of a degree Celsius (`°C * 10`, zero float).
    pub fn read_temp_c_x10(&mut self) -> Step<i16> {
        read_temp_c_x10(&mut self.bus, self.config.accel_address)
    }

    /// Reads accelerometer, gyroscope, and die temperature in pure integer fixed-point units
    /// (zero float codegen).
    pub fn read_fixed(&mut self) -> Step<FixedSample> {
        let accel = self.read_accel_raw()?;
        let gyro = self.read_gyro_raw()?;
        let temp_c_x10 = self.read_temp_c_x10()?;
        Ok(FixedSample {
            accel_mg: scale_accel_mg(accel, self.config.accel_range),
            gyro_mdps: scale_gyro_mdps(gyro, self.config.gyro_range),
            temp_c_x10,
        })
    }

    /// Reads accelerometer in SI units (m/s²).
    pub fn read_accel(&mut self) -> Step<Vector3> {
        Ok(to_vector(
            self.read_accel_raw()?,
            self.config.accel_range.scale_mps2(),
        ))
    }

    /// Reads gyroscope in SI units (rad/s).
    pub fn read_gyro(&mut self) -> Step<Vector3> {
        Ok(to_vector(
            self.read_gyro_raw()?,
            self.config.gyro_range.scale_rads(),
        ))
    }
}

impl<B> Bmi088I2c<B> {
    /// Sets the unit's calibration of one sensor (its [`Correction::sensor`]), which its contract's
    /// readings go through from now on. `read_accel` and `read_gyro` stay raw.
    ///
    /// [`Correction::sensor`]: lemnos_axis_cal::Correction::sensor
    pub fn set_calibration(
        &mut self,
        sensor: lemnos_axis_cal::Sensor,
        calibration: Option<lemnos_axis_cal::Correction>,
    ) {
        match sensor {
            lemnos_axis_cal::Sensor::Accel => self.accel_cal = calibration,
            lemnos_axis_cal::Sensor::Gyro => self.gyro_cal = calibration,
            lemnos_axis_cal::Sensor::Mag => {}
        }
    }
}

fn calibrated(cal: Option<&lemnos_axis_cal::Correction>, v: Vector3) -> Vector3 {
    let [x, y, z] = lemnos_axis_cal::apply(cal, [v.x, v.y, v.z]);
    Vector3 { x, y, z }
}

impl<B: I2c> Accelerometer for Bmi088I2c<B> {
    fn read(&mut self) -> lemnos_core::Result<Vector3> {
        let raw = self.read_accel().map_err(|e| e.status())?;
        Ok(calibrated(self.accel_cal.as_ref(), raw))
    }

    fn calibration(&mut self) -> lemnos_core::Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.accel_cal.as_ref()))
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }
}

impl<B: I2c> Gyroscope for Bmi088I2c<B> {
    fn read(&mut self) -> lemnos_core::Result<Vector3> {
        let raw = self.read_gyro().map_err(|e| e.status())?;
        Ok(calibrated(self.gyro_cal.as_ref(), raw))
    }

    fn calibration(&mut self) -> lemnos_core::Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.gyro_cal.as_ref()))
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> lemnos_core::Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }
}

#[cfg(feature = "async")]
async fn write_checked_async<B: lemnos_hal::asynch::RegisterBus>(
    regs: &mut B,
    address: u16,
    value: u8,
    mask: u8,
) -> Step<()> {
    regs.write8(address, value).await?;
    let read = regs.read8(address).await?;
    if read & mask == value & mask {
        Ok(())
    } else {
        Err(Failure::Register(RegisterError::Mismatch {
            address,
            wrote: u32::from(value),
            read: u32::from(read),
        }))
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> Bmi088I2c<B> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Step<()> {
        use lemnos_hal::asynch::RegisterBus as _;

        {
            let mut regs = I2cRegisters::new(
                &mut self.bus,
                self.config.accel_address,
                AddressWidth::Bits8,
            );
            let _ = regs.write8(ACC_SOFTRESET, SOFT_RESET).await;
            delay.delay_ms(ACCEL_RESET_WAIT_MS).await;
            if regs.read8(ACC_CHIP_ID).await? != ACCEL_CHIP_ID {
                return Err(Failure::WrongChip);
            }
            regs.write8(ACC_PWR_CONF, 0x00).await?;
            delay.delay_ms(ACCEL_SUSPEND_WAIT_MS).await;
            regs.write8(ACC_PWR_CTRL, 0x04).await?;
            delay.delay_ms(ACCEL_POWER_ON_WAIT_MS).await;
            write_checked_async(&mut regs, ACC_RANGE, self.config.accel_range as u8, 0x03).await?;
            write_checked_async(&mut regs, ACC_CONF, self.config.accel_rate as u8, 0x0f).await?;
        }

        {
            let mut regs =
                I2cRegisters::new(&mut self.bus, self.config.gyro_address, AddressWidth::Bits8);
            let _ = regs.write8(GYR_SOFTRESET, SOFT_RESET).await;
            delay.delay_ms(GYRO_RESET_WAIT_MS).await;
            if regs.read8(GYR_CHIP_ID).await? != GYRO_CHIP_ID {
                return Err(Failure::WrongChip);
            }
            regs.write8(GYR_LPM1, 0x00).await?;
            write_checked_async(&mut regs, GYR_RANGE, self.config.gyro_range as u8, 0x07).await?;
            write_checked_async(&mut regs, GYR_BANDWIDTH, self.config.gyro_rate as u8, 0x07)
                .await?;
        }
        Ok(())
    }

    /// Async twin of [`read_accel_raw`](Self::read_accel_raw).
    pub async fn read_accel_raw_async(&mut self) -> Step<[i16; 3]> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut bytes = [0u8; 6];
        I2cRegisters::new(
            &mut self.bus,
            self.config.accel_address,
            AddressWidth::Bits8,
        )
        .read_burst(ACC_DATA, &mut bytes)
        .await?;
        Ok(axes(&bytes))
    }

    /// Async twin of [`read_gyro_raw`](Self::read_gyro_raw).
    pub async fn read_gyro_raw_async(&mut self) -> Step<[i16; 3]> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut bytes = [0u8; 6];
        I2cRegisters::new(&mut self.bus, self.config.gyro_address, AddressWidth::Bits8)
            .read_burst(GYR_DATA, &mut bytes)
            .await?;
        Ok(axes(&bytes))
    }

    /// Async twin of [`read_temp_c_x10`](Self::read_temp_c_x10).
    pub async fn read_temp_c_x10_async(&mut self) -> Step<i16> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut raw = [0u8; 2];
        I2cRegisters::new(
            &mut self.bus,
            self.config.accel_address,
            AddressWidth::Bits8,
        )
        .read_burst(ACC_TEMP_MSB, &mut raw)
        .await?;
        Ok(decode_temp_c_x10(raw[0], raw[1]))
    }

    /// Async twin of [`read_fixed`](Self::read_fixed).
    pub async fn read_fixed_async(&mut self) -> Step<FixedSample> {
        let accel = self.read_accel_raw_async().await?;
        let gyro = self.read_gyro_raw_async().await?;
        let temp_c_x10 = self.read_temp_c_x10_async().await?;
        Ok(FixedSample {
            accel_mg: scale_accel_mg(accel, self.config.accel_range),
            gyro_mdps: scale_gyro_mdps(gyro, self.config.gyro_range),
            temp_c_x10,
        })
    }

    /// Async twin of [`read_accel`](Self::read_accel).
    pub async fn read_accel_async(&mut self) -> Step<Vector3> {
        Ok(to_vector(
            self.read_accel_raw_async().await?,
            self.config.accel_range.scale_mps2(),
        ))
    }

    /// Async twin of [`read_gyro`](Self::read_gyro).
    pub async fn read_gyro_async(&mut self) -> Step<Vector3> {
        Ok(to_vector(
            self.read_gyro_raw_async().await?,
            self.config.gyro_range.scale_rads(),
        ))
    }

    /// Reads the internal die temperature in hundredths of a degree Celsius (`°C * 100`,
    /// pure integer math, zero floats).
    pub async fn read_temp_c_x100_async(&mut self) -> Step<i16> {
        use lemnos_hal::asynch::RegisterBus as _;
        let mut raw = [0u8; 2];
        I2cRegisters::new(
            &mut self.bus,
            self.config.accel_address,
            AddressWidth::Bits8,
        )
        .read_burst(ACC_TEMP_MSB, &mut raw)
        .await?;
        Ok(decode_temp_c_x100(raw[0], raw[1]))
    }
}

impl<B: I2c> Bmi088I2c<B> {
    /// Reads the internal die temperature in hundredths of a degree Celsius (`°C * 100`,
    /// pure integer math, zero floats).
    pub fn read_temp_c_x100(&mut self) -> Step<i16> {
        let mut raw = [0u8; 2];
        bus_regs(&mut self.bus, self.config.accel_address).read_burst(ACC_TEMP_MSB, &mut raw)?;
        Ok(decode_temp_c_x100(raw[0], raw[1]))
    }
}

impl<B: I2c> TempSensor for Bmi088I2c<B> {
    fn read_temp_c_x100(&mut self) -> lemnos_core::Result<i16> {
        Bmi088I2c::read_temp_c_x100(self).map_err(|e| e.status())
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Bmi088I2c<B> {
    async fn read_temp_c_x100_async(&mut self) -> lemnos_core::Result<i16> {
        Bmi088I2c::read_temp_c_x100_async(self)
            .await
            .map_err(|e| e.status())
    }
}

impl<B: I2c> Imu6Dof for Bmi088I2c<B> {
    fn read_imu_fixed(&mut self) -> lemnos_core::Result<ImuFixedSample> {
        let accel = self.read_accel_raw().map_err(|e| e.status())?;
        let gyro = self.read_gyro_raw().map_err(|e| e.status())?;
        let temp_c_x100 = self.read_temp_c_x100().map_err(|e| e.status())?;
        Ok(ImuFixedSample {
            accel_mg: scale_accel_mg(accel, self.config.accel_range),
            gyro_mdps: scale_gyro_mdps(gyro, self.config.gyro_range),
            temp_c_x100,
        })
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncImu6Dof for Bmi088I2c<B> {
    async fn read_imu_fixed_async(&mut self) -> lemnos_core::Result<ImuFixedSample> {
        let accel = self.read_accel_raw_async().await.map_err(|e| e.status())?;
        let gyro = self.read_gyro_raw_async().await.map_err(|e| e.status())?;
        let temp_c_x100 = self
            .read_temp_c_x100_async()
            .await
            .map_err(|e| e.status())?;
        Ok(ImuFixedSample {
            accel_mg: scale_accel_mg(accel, self.config.accel_range),
            gyro_mdps: scale_gyro_mdps(gyro, self.config.gyro_range),
            temp_c_x100,
        })
    }
}
