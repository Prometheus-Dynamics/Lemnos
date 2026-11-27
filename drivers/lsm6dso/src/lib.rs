//! Generic, board-agnostic STMicroelectronics LSM6DSO / LSM6DSOX 6-axis IMU (3-axis accelerometer,
//! 3-axis gyroscope, and internal die temperature sensor) over I2C.
//!
//! Status: `untested on board`.
//!
//! Reads coherent 14-byte little-endian bursts from `OUT_TEMP_L..=OUTZ_H_A` (`0x20..=0x2D`) with
//! Block Data Update (`BDU`) and address auto-increment (`IF_INC`) enabled, converting raw signed
//! 16-bit counts into fixed-point integer telemetry (`accel_mg`, `gyro_mdps`, `temp_c_x100`,
//! `temp_mc`) using pure 32-bit integer arithmetic with zero floating-point codegen, zero 64-bit
//! divisions, and zero steady-state allocations. Implements [`Imu6Dof`] and [`TempSensor`] (and
//! [`AsyncImu6Dof`] / [`AsyncTempSensor`] under `feature = "async"`).
//!
//! Register addresses, `WHO_AM_I` (`0x6C`), non-monotonic `FS_XL` full-scale encoding (Table 52,
//! `XL_FS_MODE = 0`), gyroscope `FS_G` / `FS_125` encoding, output data rates, software reset
//! (`CTRL3_C` bit 0 self-clearing), `BDU | IF_INC`, data-ready status (`STATUS_REG`), linear and
//! angular sensitivities, and temperature scaling (`256 LSB/°C`, `+25 °C` offset) follow the
//! STMicroelectronics LSM6DSO Datasheet (DS12140, Rev. 3), the LSM6DSOX Datasheet (DS12814), and
//! Linux v6.12 `drivers/iio/imu/st_lsm6dsx/`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_imu::AsyncImu6Dof;
pub use lemnos_contract_imu::{Imu6Dof, ImuFixedSample};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address with `SDO/SA0` tied low.
pub const ADDR_LOW: u8 = 0x6A;
/// 7-bit I2C address with `SDO/SA0` tied high.
pub const ADDR_HIGH: u8 = 0x6B;
/// Default 7-bit I2C address (`ADDR_LOW`, `0x6A`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;
/// Expected value read from [`reg::WHO_AM_I`] (shared by LSM6DSO and LSM6DSOX).
pub const WHO_AM_I_VALUE: u8 = 0x6C;

/// Delay between `CTRL3_C.SW_RESET` poll attempts, in milliseconds.
const SOFT_RESET_POLL_MS: u32 = 1;
/// Maximum number of 1 ms poll attempts (20 ms total) before [`Lsm6dso::soft_reset`] times out.
const SOFT_RESET_MAX_POLLS: u32 = 20;

/// LSM6DSO / LSM6DSOX register addresses and bit masks (DS12140 Rev. 3 / DS12814).
pub mod reg {
    /// Device identifier (`0x6C`).
    pub const WHO_AM_I: u8 = 0x0F;
    /// Accelerometer control (`ODR_XL[7:4]`, `FS_XL[3:2]`, `LPF2_XL_EN[1]`).
    pub const CTRL1_XL: u8 = 0x10;
    /// Gyroscope control (`ODR_G[7:4]`, `FS_G[3:2]`, `FS_125[1]`).
    pub const CTRL2_G: u8 = 0x11;
    /// Control register 3 (`BOOT[7]`, `BDU[6]`, `IF_INC[2]`, `SW_RESET[0]`).
    pub const CTRL3_C: u8 = 0x12;
    /// Control register 4.
    pub const CTRL4_C: u8 = 0x13;
    /// Data-ready status register (`TDA[2]`, `GDA[1]`, `XLDA[0]`).
    pub const STATUS_REG: u8 = 0x1E;
    /// Die temperature low byte (`OUT_TEMP_L..=OUT_TEMP_H`: `0x20..=0x21`, signed 16-bit LE).
    pub const OUT_TEMP_L: u8 = 0x20;
    /// Gyroscope X-axis low byte (`OUTX_L_G..=OUTZ_H_G`: `0x22..=0x27`, signed 16-bit LE).
    pub const OUTX_L_G: u8 = 0x22;
    /// Accelerometer X-axis low byte (`OUTX_L_A..=OUTZ_H_A`: `0x28..=0x2D`, signed 16-bit LE).
    pub const OUTX_L_A: u8 = 0x28;

    /// `CTRL3_C` bit 6 (`BDU`): block data update until both LSB and MSB are read.
    pub const CTRL3_BDU: u8 = 0x40;
    /// `CTRL3_C` bit 2 (`IF_INC`): auto-increment register address on multi-byte accesses.
    pub const CTRL3_IF_INC: u8 = 0x04;
    /// `CTRL3_C` bit 0 (`SW_RESET`): trigger software reset (self-clearing).
    pub const CTRL3_SW_RESET: u8 = 0x01;

    /// `STATUS_REG` bit 0 (`XLDA`): new accelerometer data available.
    pub const STATUS_XLDA: u8 = 0x01;
    /// `STATUS_REG` bit 1 (`GDA`): new gyroscope data available.
    pub const STATUS_GDA: u8 = 0x02;
    /// `STATUS_REG` bit 2 (`TDA`): new temperature data available.
    pub const STATUS_TDA: u8 = 0x04;
}

/// Accelerometer full-scale range (`CTRL1_XL.FS_XL[3:2]` with default `XL_FS_MODE = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AccelRange {
    /// ±2 g (`0.061 mg/LSB`, `FS_XL = 0b00`, default).
    #[default]
    G2,
    /// ±4 g (`0.122 mg/LSB`, `FS_XL = 0b10`).
    G4,
    /// ±8 g (`0.244 mg/LSB`, `FS_XL = 0b11`).
    G8,
    /// ±16 g (`0.488 mg/LSB`, `FS_XL = 0b01`).
    G16,
}

impl AccelRange {
    /// Returns the 2-bit `FS_XL` field value per ST DS12140 Table 52 (`XL_FS_MODE = 0`):
    /// `G2 => 0b00`, `G16 => 0b01`, `G4 => 0b10`, `G8 => 0b11`.
    pub const fn fs_bits(self) -> u8 {
        match self {
            Self::G2 => 0b00,
            Self::G16 => 0b01,
            Self::G4 => 0b10,
            Self::G8 => 0b11,
        }
    }

    /// Datasheet linear sensitivity in micro-g per LSB (`61`, `122`, `244`, or `488`).
    pub const fn scale_ug(self) -> i32 {
        match self {
            Self::G2 => 61,
            Self::G4 => 122,
            Self::G8 => 244,
            Self::G16 => 488,
        }
    }
}

/// Gyroscope full-scale range (`CTRL2_G.FS_G[3:2]` and `FS_125[1]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum GyroRange {
    /// ±125 deg/s (`4.375 mdps/LSB`, `FS_125 = 1`).
    Dps125,
    /// ±250 deg/s (`8.75 mdps/LSB`, default).
    #[default]
    Dps250,
    /// ±500 deg/s (`17.5 mdps/LSB`).
    Dps500,
    /// ±1000 deg/s (`35.0 mdps/LSB`).
    Dps1000,
    /// ±2000 deg/s (`70.0 mdps/LSB`).
    Dps2000,
}

impl GyroRange {
    /// Returns the `CTRL2_G[3:1]` (`FS_G[1:0] | FS_125`) bit pattern for this range.
    pub const fn ctrl2_fs_bits(self) -> u8 {
        match self {
            Self::Dps125 => 0x02,
            Self::Dps250 => 0x00,
            Self::Dps500 => 0x04,
            Self::Dps1000 => 0x08,
            Self::Dps2000 => 0x0C,
        }
    }
}

/// Output data rate (`CTRL1_XL.ODR_XL[7:4]` and `CTRL2_G.ODR_G[7:4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Odr {
    /// Sensor powered down (`0x0`).
    PowerDown = 0x0,
    /// 12.5 Hz (`0x1`).
    Hz12_5 = 0x1,
    /// 26 Hz (`0x2`).
    Hz26 = 0x2,
    /// 52 Hz (`0x3`).
    Hz52 = 0x3,
    /// 104 Hz (`0x4`, default).
    #[default]
    Hz104 = 0x4,
    /// 208 Hz (`0x5`).
    Hz208 = 0x5,
    /// 416 Hz (`0x6`).
    Hz416 = 0x6,
    /// 833 Hz (`0x7`).
    Hz833 = 0x7,
    /// 1.66 kHz (`0x8`).
    Hz1660 = 0x8,
    /// 3.33 kHz (`0x9`).
    Hz3330 = 0x9,
    /// 6.66 kHz (`0xA`).
    Hz6660 = 0xA,
}

/// Configuration for [`Lsm6dso::init`].
///
/// [`Default`] selects `AccelRange::G2`, `GyroRange::Dps250`, `Odr::Hz104` for both
/// accelerometer and gyroscope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImuConfig {
    /// Accelerometer full-scale range.
    pub accel_range: AccelRange,
    /// Gyroscope full-scale range.
    pub gyro_range: GyroRange,
    /// Accelerometer output data rate.
    pub accel_odr: Odr,
    /// Gyroscope output data rate.
    pub gyro_odr: Odr,
}

impl Default for ImuConfig {
    fn default() -> Self {
        Self {
            accel_range: AccelRange::G2,
            gyro_range: GyroRange::Dps250,
            accel_odr: Odr::Hz104,
            gyro_odr: Odr::Hz104,
        }
    }
}

impl ImuConfig {
    /// Encodes [`reg::CTRL1_XL`] (`ODR_XL[7:4] | FS_XL[3:2]`).
    pub const fn ctrl1_xl(self) -> u8 {
        ((self.accel_odr as u8) << 4) | (self.accel_range.fs_bits() << 2)
    }

    /// Encodes [`reg::CTRL2_G`] (`ODR_G[7:4] | FS_G[3:2] | FS_125[1]`).
    pub const fn ctrl2_g(self) -> u8 {
        ((self.gyro_odr as u8) << 4) | self.gyro_range.ctrl2_fs_bits()
    }
}

/// Raw [`reg::STATUS_REG`] (`0x1E`) snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DataStatus(pub u8);

impl DataStatus {
    /// Returns `true` if new accelerometer data is available (`STATUS_XLDA`, bit 0).
    pub const fn accel_ready(self) -> bool {
        (self.0 & reg::STATUS_XLDA) != 0
    }

    /// Returns `true` if new gyroscope data is available (`STATUS_GDA`, bit 1).
    pub const fn gyro_ready(self) -> bool {
        (self.0 & reg::STATUS_GDA) != 0
    }

    /// Returns `true` if new temperature data is available (`STATUS_TDA`, bit 2).
    pub const fn temp_ready(self) -> bool {
        (self.0 & reg::STATUS_TDA) != 0
    }
}

/// Raw signed 16-bit counts read in one 14-byte little-endian burst starting at
/// [`reg::OUT_TEMP_L`] (`0x20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawSample {
    /// Raw die temperature count (`OUT_TEMP_L..=OUT_TEMP_H`, `0x20..=0x21`).
    pub temp: i16,
    /// Raw gyroscope `[x, y, z]` counts (`OUTX_L_G..=OUTZ_H_G`, `0x22..=0x27`).
    pub gyro: [i16; 3],
    /// Raw accelerometer `[x, y, z]` counts (`OUTX_L_A..=OUTZ_H_A`, `0x28..=0x2D`).
    pub accel: [i16; 3],
}

/// Signed 32-bit integer division rounded to nearest integer (half away from zero), for positive
/// `den`.
const fn round_div_i32(num: i32, den: i32) -> i32 {
    let half = den / 2;
    if num >= 0 {
        (num + half) / den
    } else {
        (num - half) / den
    }
}

/// Converts a raw signed 16-bit accelerometer count to milli-g (`1000` = `1.000 g`) using pure
/// 32-bit nearest-integer arithmetic (`round(raw * scale_ug / 1000)`).
///
/// Datasheet sensitivities (DS12140 Table 2): `0.061` (±2 g), `0.122` (±4 g), `0.244` (±8 g),
/// `0.488 mg/LSB` (±16 g). Maximum intermediate magnitude is `32_768 * 488 + 500 = 15_991_284 <
/// i32::MAX`.
pub const fn raw_accel_to_mg(raw: i16, range: AccelRange) -> i32 {
    round_div_i32((raw as i32) * range.scale_ug(), 1_000)
}

/// Converts a raw signed 16-bit gyroscope count to milli-degrees per second (`1000` = `1.000 dps`)
/// using pure 32-bit nearest-integer arithmetic.
///
/// Datasheet sensitivities (DS12140 Table 2): `4.375` (±125 dps = `35/8`), `8.75` (±250 dps =
/// `35/4`), `17.5` (±500 dps = `35/2`), `35.0` (±1000 dps), and `70.0 mdps/LSB` (±2000 dps).
/// Maximum intermediate magnitude is `32_768 * 70 = 2_293_760 < i32::MAX`.
pub const fn raw_gyro_to_mdps(raw: i16, range: GyroRange) -> i32 {
    let r = raw as i32;
    match range {
        GyroRange::Dps125 => round_div_i32(r * 35, 8),
        GyroRange::Dps250 => round_div_i32(r * 35, 4),
        GyroRange::Dps500 => round_div_i32(r * 35, 2),
        GyroRange::Dps1000 => r * 35,
        GyroRange::Dps2000 => r * 70,
    }
}

/// Converts a raw signed 16-bit die temperature count to hundredths of a degree Celsius
/// (`2500` = `+25.00 °C`) using pure 32-bit nearest-integer arithmetic.
///
/// Datasheet formula: `25.0 °C + raw / 256`. In `°C * 100`: `100 / 256 = 25 / 64` exactly.
/// Maximum intermediate magnitude is `32_768 * 25 + 32 = 819_232 < i32::MAX`, and the full
/// output range (`-10_300..=+15_300`) fits in `i16`.
pub const fn raw_temp_to_c_x100(raw: i16) -> i16 {
    let delta = round_div_i32((raw as i32) * 25, 64);
    (2_500 + delta) as i16
}

/// Converts a raw signed 16-bit die temperature count to milli-degrees Celsius
/// (`25_000` = `+25.000 °C`) using pure 32-bit nearest-integer arithmetic.
///
/// Datasheet formula: `25.0 °C + raw / 256`. In `m°C`: `1000 / 256 = 125 / 32` exactly.
/// Maximum intermediate magnitude is `32_768 * 125 + 16 = 4_096_016 < i32::MAX`.
pub const fn raw_temp_to_mc(raw: i16) -> i32 {
    let delta = round_div_i32((raw as i32) * 125, 32);
    25_000 + delta
}

/// Decodes a 14-byte little-endian burst starting at [`reg::OUT_TEMP_L`] (`0x20`) into a
/// [`RawSample`] (`temp` at `[0..2]`, `gyro` at `[2..8]`, `accel` at `[8..14]`).
pub const fn decode_burst(buf: [u8; 14]) -> RawSample {
    RawSample {
        temp: i16::from_le_bytes([buf[0], buf[1]]),
        gyro: [
            i16::from_le_bytes([buf[2], buf[3]]),
            i16::from_le_bytes([buf[4], buf[5]]),
            i16::from_le_bytes([buf[6], buf[7]]),
        ],
        accel: [
            i16::from_le_bytes([buf[8], buf[9]]),
            i16::from_le_bytes([buf[10], buf[11]]),
            i16::from_le_bytes([buf[12], buf[13]]),
        ],
    }
}

/// Scales a [`RawSample`] into fixed-point integer telemetry ([`ImuFixedSample`]).
pub const fn scale_sample(
    raw: RawSample,
    accel_range: AccelRange,
    gyro_range: GyroRange,
) -> ImuFixedSample {
    ImuFixedSample {
        accel_mg: [
            raw_accel_to_mg(raw.accel[0], accel_range),
            raw_accel_to_mg(raw.accel[1], accel_range),
            raw_accel_to_mg(raw.accel[2], accel_range),
        ],
        gyro_mdps: [
            raw_gyro_to_mdps(raw.gyro[0], gyro_range),
            raw_gyro_to_mdps(raw.gyro[1], gyro_range),
            raw_gyro_to_mdps(raw.gyro[2], gyro_range),
        ],
        temp_c_x100: raw_temp_to_c_x100(raw.temp),
    }
}

/// Generic STMicroelectronics LSM6DSO / LSM6DSOX 6-axis I2C IMU driver.
#[derive(Debug)]
pub struct Lsm6dso<I> {
    bus: I,
    address: u8,
    config: ImuConfig,
}

impl<I> Lsm6dso<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `Status::INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            config: ImuConfig::default(),
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x6A`) with default cached configuration
    /// (`AccelRange::G2`, `GyroRange::Dps250`, `Odr::Hz104` for both sensors).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: ImuConfig {
                accel_range: AccelRange::G2,
                gyro_range: GyroRange::Dps250,
                accel_odr: Odr::Hz104,
                gyro_odr: Odr::Hz104,
            },
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active cached [`ImuConfig`].
    pub const fn config(&self) -> ImuConfig {
        self.config
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> I {
        self.bus
    }
}

impl<I: I2c> Lsm6dso<I> {
    /// Reads [`reg::WHO_AM_I`] (`0x0F`) and verifies it equals [`WHO_AM_I_VALUE`] (`0x6C`).
    ///
    /// Returns `Status::NO_DEVICE` if the reported ID does not match.
    pub fn probe(&mut self) -> Result<()> {
        let id = self.read_reg(reg::WHO_AM_I)?;
        if id != WHO_AM_I_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Triggers software reset (`CTRL3_C = SW_RESET | IF_INC`) and polls bit 0 clearing with 1 ms
    /// delays up to 20 ms.
    ///
    /// Returns `Status::TIMED_OUT` if `SW_RESET` remains set after 20 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CTRL3_C, reg::CTRL3_SW_RESET | reg::CTRL3_IF_INC)?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS);
            let ctrl3 = self.read_reg(reg::CTRL3_C)?;
            if (ctrl3 & reg::CTRL3_SW_RESET) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Probes `WHO_AM_I` (`0x6C`), soft-resets the chip, enables `BDU | IF_INC` in `CTRL3_C`,
    /// writes `CTRL1_XL` and `CTRL2_G`, and caches `config`.
    ///
    /// Returns `Status::NO_DEVICE` if `WHO_AM_I` does not match, without resetting or modifying
    /// configuration registers.
    pub fn init<D: DelayNs>(&mut self, config: ImuConfig, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_reg(reg::CTRL3_C, reg::CTRL3_BDU | reg::CTRL3_IF_INC)?;
        self.write_reg(reg::CTRL1_XL, config.ctrl1_xl())?;
        self.write_reg(reg::CTRL2_G, config.ctrl2_g())?;
        self.config = config;
        Ok(())
    }

    /// Powers down both accelerometer and gyroscope (`CTRL1_XL = 0`, `CTRL2_G = 0`).
    pub fn set_power_down(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL1_XL, 0x00)?;
        self.write_reg(reg::CTRL2_G, 0x00)
    }

    /// Reads [`reg::STATUS_REG`] (`0x1E`) and returns data-ready flags.
    pub fn read_status(&mut self) -> Result<DataStatus> {
        let raw = self.read_reg(reg::STATUS_REG)?;
        Ok(DataStatus(raw))
    }

    /// Reads die temperature, gyroscope, and accelerometer in one 14-byte little-endian burst
    /// starting at [`reg::OUT_TEMP_L`] (`0x20`).
    pub fn read_raw(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 14];
        self.read_burst(reg::OUT_TEMP_L, &mut buf)?;
        Ok(decode_burst(buf))
    }

    /// Reads one coherent 6-axis + die-temperature sample in fixed-point integer units.
    pub fn read_imu_fixed(&mut self) -> Result<ImuFixedSample> {
        let raw = self.read_raw()?;
        Ok(scale_sample(
            raw,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    /// Reads the internal die temperature in hundredths of a degree Celsius (`°C * 100`).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_c_x100(raw))
    }

    /// Reads the internal die temperature in milli-degrees Celsius (`m°C`).
    pub fn read_temp_mc(&mut self) -> Result<i32> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_mc(raw))
    }

    fn read_temp_raw(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::OUT_TEMP_L, &mut buf)?;
        Ok(i16::from_le_bytes(buf))
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .map_err(i2c_status)
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> Imu6Dof for Lsm6dso<I> {
    fn read_imu_fixed(&mut self) -> Result<ImuFixedSample> {
        Lsm6dso::read_imu_fixed(self)
    }
}

impl<I: I2c> TempSensor for Lsm6dso<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Lsm6dso::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Lsm6dso<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        let id = self.read_reg_async(reg::WHO_AM_I).await?;
        if id != WHO_AM_I_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::CTRL3_C, reg::CTRL3_SW_RESET | reg::CTRL3_IF_INC)
            .await?;
        for _ in 0..SOFT_RESET_MAX_POLLS {
            delay.delay_ms(SOFT_RESET_POLL_MS).await;
            let ctrl3 = self.read_reg_async(reg::CTRL3_C).await?;
            if (ctrl3 & reg::CTRL3_SW_RESET) == 0 {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: ImuConfig,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_reg_async(reg::CTRL3_C, reg::CTRL3_BDU | reg::CTRL3_IF_INC)
            .await?;
        self.write_reg_async(reg::CTRL1_XL, config.ctrl1_xl())
            .await?;
        self.write_reg_async(reg::CTRL2_G, config.ctrl2_g()).await?;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL1_XL, 0x00).await?;
        self.write_reg_async(reg::CTRL2_G, 0x00).await
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<DataStatus> {
        let raw = self.read_reg_async(reg::STATUS_REG).await?;
        Ok(DataStatus(raw))
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 14];
        self.read_burst_async(reg::OUT_TEMP_L, &mut buf).await?;
        Ok(decode_burst(buf))
    }

    /// Async twin of [`read_imu_fixed`](Self::read_imu_fixed).
    pub async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample> {
        let raw = self.read_raw_async().await?;
        Ok(scale_sample(
            raw,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw_async().await?;
        Ok(raw_temp_to_c_x100(raw))
    }

    /// Async twin of [`read_temp_mc`](Self::read_temp_mc).
    pub async fn read_temp_mc_async(&mut self) -> Result<i32> {
        let raw = self.read_temp_raw_async().await?;
        Ok(raw_temp_to_mc(raw))
    }

    async fn read_temp_raw_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::OUT_TEMP_L, &mut buf).await?;
        Ok(i16::from_le_bytes(buf))
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }

    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncImu6Dof for Lsm6dso<I> {
    async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample> {
        Lsm6dso::read_imu_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Lsm6dso<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Lsm6dso::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fs_xl_encoding_matches_st_non_monotonic_table() {
        assert_eq!(AccelRange::G2.fs_bits(), 0b00);
        assert_eq!(AccelRange::G16.fs_bits(), 0b01);
        assert_eq!(AccelRange::G4.fs_bits(), 0b10);
        assert_eq!(AccelRange::G8.fs_bits(), 0b11);
    }

    #[test]
    fn ctrl2_gyro_fs_encoding_matches_datasheet() {
        assert_eq!(GyroRange::Dps250.ctrl2_fs_bits(), 0x00);
        assert_eq!(GyroRange::Dps125.ctrl2_fs_bits(), 0x02);
        assert_eq!(GyroRange::Dps500.ctrl2_fs_bits(), 0x04);
        assert_eq!(GyroRange::Dps1000.ctrl2_fs_bits(), 0x08);
        assert_eq!(GyroRange::Dps2000.ctrl2_fs_bits(), 0x0C);
    }

    #[test]
    fn data_status_flags_decode_all_bits() {
        let empty = DataStatus(0x00);
        assert!(!empty.accel_ready());
        assert!(!empty.gyro_ready());
        assert!(!empty.temp_ready());

        let accel_only = DataStatus(reg::STATUS_XLDA);
        assert!(accel_only.accel_ready());
        assert!(!accel_only.gyro_ready());
        assert!(!accel_only.temp_ready());

        let gyro_only = DataStatus(reg::STATUS_GDA);
        assert!(!gyro_only.accel_ready());
        assert!(gyro_only.gyro_ready());
        assert!(!gyro_only.temp_ready());

        let temp_only = DataStatus(reg::STATUS_TDA);
        assert!(!temp_only.accel_ready());
        assert!(!temp_only.gyro_ready());
        assert!(temp_only.temp_ready());

        let all = DataStatus(reg::STATUS_XLDA | reg::STATUS_GDA | reg::STATUS_TDA);
        assert!(all.accel_ready());
        assert!(all.gyro_ready());
        assert!(all.temp_ready());
    }

    #[test]
    fn accel_scaling_matches_ds12140_across_all_ranges_and_extremes() {
        assert_eq!(raw_accel_to_mg(0, AccelRange::G2), 0);
        assert_eq!(raw_accel_to_mg(1_000, AccelRange::G2), 61);
        assert_eq!(raw_accel_to_mg(-1_000, AccelRange::G2), -61);
        assert_eq!(raw_accel_to_mg(16_393, AccelRange::G2), 1_000);
        assert_eq!(raw_accel_to_mg(-16_393, AccelRange::G2), -1_000);

        assert_eq!(raw_accel_to_mg(1_000, AccelRange::G4), 122);
        assert_eq!(raw_accel_to_mg(-1_000, AccelRange::G4), -122);
        assert_eq!(raw_accel_to_mg(8_197, AccelRange::G4), 1_000);

        assert_eq!(raw_accel_to_mg(1_000, AccelRange::G8), 244);
        assert_eq!(raw_accel_to_mg(-1_000, AccelRange::G8), -244);
        assert_eq!(raw_accel_to_mg(4_098, AccelRange::G8), 1_000);

        assert_eq!(raw_accel_to_mg(1_000, AccelRange::G16), 488);
        assert_eq!(raw_accel_to_mg(-1_000, AccelRange::G16), -488);
        assert_eq!(raw_accel_to_mg(2_049, AccelRange::G16), 1_000);

        // Rounding half-away-from-zero check: 500 * 61 / 1000 = 30.5 -> 31.
        assert_eq!(raw_accel_to_mg(500, AccelRange::G2), 31);
        assert_eq!(raw_accel_to_mg(-500, AccelRange::G2), -31);

        // Full-scale endpoints without overflow.
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G2), -1_999);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G2), 1_999);
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G4), -3_998);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G4), 3_998);
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G8), -7_995);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G8), 7_995);
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G16), -15_991);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G16), 15_990);
    }

    #[test]
    fn gyro_scaling_matches_ds12140_across_all_five_ranges_and_extremes() {
        for range in [
            GyroRange::Dps125,
            GyroRange::Dps250,
            GyroRange::Dps500,
            GyroRange::Dps1000,
            GyroRange::Dps2000,
        ] {
            assert_eq!(raw_gyro_to_mdps(0, range), 0);
        }

        // Exact integer points and rounding boundaries.
        assert_eq!(raw_gyro_to_mdps(8, GyroRange::Dps125), 35);
        assert_eq!(raw_gyro_to_mdps(-8, GyroRange::Dps125), -35);
        assert_eq!(raw_gyro_to_mdps(1, GyroRange::Dps125), 4); // 4.375 -> 4
        assert_eq!(raw_gyro_to_mdps(2, GyroRange::Dps125), 9); // 8.75 -> 9
        assert_eq!(raw_gyro_to_mdps(-2, GyroRange::Dps125), -9);

        assert_eq!(raw_gyro_to_mdps(4, GyroRange::Dps250), 35);
        assert_eq!(raw_gyro_to_mdps(-4, GyroRange::Dps250), -35);
        assert_eq!(raw_gyro_to_mdps(1, GyroRange::Dps250), 9); // 8.75 -> 9
        assert_eq!(raw_gyro_to_mdps(2, GyroRange::Dps250), 18); // 17.5 -> 18

        assert_eq!(raw_gyro_to_mdps(2, GyroRange::Dps500), 35);
        assert_eq!(raw_gyro_to_mdps(-2, GyroRange::Dps500), -35);
        assert_eq!(raw_gyro_to_mdps(1, GyroRange::Dps500), 18); // 17.5 -> 18
        assert_eq!(raw_gyro_to_mdps(-1, GyroRange::Dps500), -18);

        assert_eq!(raw_gyro_to_mdps(1, GyroRange::Dps1000), 35);
        assert_eq!(raw_gyro_to_mdps(-100, GyroRange::Dps1000), -3_500);

        assert_eq!(raw_gyro_to_mdps(1, GyroRange::Dps2000), 70);
        assert_eq!(raw_gyro_to_mdps(-100, GyroRange::Dps2000), -7_000);

        // Full-scale endpoints without overflow.
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps125), -143_360);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps125), 143_356);
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps250), -286_720);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps250), 286_711);
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps500), -573_440);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps500), 573_423);
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps1000), -1_146_880);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps1000), 1_146_845);
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps2000), -2_293_760);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps2000), 2_293_690);
    }

    #[test]
    fn temperature_scaling_matches_datasheet_formula() {
        assert_eq!(raw_temp_to_c_x100(0), 2_500);
        assert_eq!(raw_temp_to_mc(0), 25_000);

        assert_eq!(raw_temp_to_c_x100(256), 2_600);
        assert_eq!(raw_temp_to_mc(256), 26_000);

        assert_eq!(raw_temp_to_c_x100(64), 2_525);
        assert_eq!(raw_temp_to_mc(64), 25_250);

        // Exact 0.00 °C point: -6400 / 256 = -25.00 °C.
        assert_eq!(raw_temp_to_c_x100(-6_400), 0);
        assert_eq!(raw_temp_to_mc(-6_400), 0);

        // -40.00 °C (-65 °C delta = -16_640 LSB).
        assert_eq!(raw_temp_to_c_x100(-16_640), -4_000);
        assert_eq!(raw_temp_to_mc(-16_640), -40_000);

        // +85.00 °C (+60 °C delta = +15_360 LSB).
        assert_eq!(raw_temp_to_c_x100(15_360), 8_500);
        assert_eq!(raw_temp_to_mc(15_360), 85_000);

        // Extremes fit without overflow.
        assert_eq!(raw_temp_to_c_x100(i16::MIN), -10_300);
        assert_eq!(raw_temp_to_c_x100(i16::MAX), 15_300);
        assert_eq!(raw_temp_to_mc(i16::MIN), -103_000);
        assert_eq!(raw_temp_to_mc(i16::MAX), 152_996);
    }

    #[test]
    fn config_encoding_and_le_burst_decoding_match_datasheet() {
        let default_cfg = ImuConfig::default();
        assert_eq!(default_cfg.ctrl1_xl(), 0x40); // ODR 104 Hz (0x4 << 4) | G2 (0b00 << 2)
        assert_eq!(default_cfg.ctrl2_g(), 0x40); // ODR 104 Hz (0x4 << 4) | Dps250 (0x00)

        let cfg = ImuConfig {
            accel_range: AccelRange::G16,  // fs_bits = 0b01 -> 0x04
            gyro_range: GyroRange::Dps125, // ctrl2_fs_bits = 0x02
            accel_odr: Odr::Hz416,         // 0x6 << 4 = 0x60
            gyro_odr: Odr::Hz833,          // 0x7 << 4 = 0x70
        };
        assert_eq!(cfg.ctrl1_xl(), 0x64);
        assert_eq!(cfg.ctrl2_g(), 0x72);

        let cfg_g4_2000 = ImuConfig {
            accel_range: AccelRange::G4,    // fs_bits = 0b10 -> 0x08
            gyro_range: GyroRange::Dps2000, // ctrl2_fs_bits = 0x0C
            accel_odr: Odr::Hz208,          // 0x5 << 4 = 0x50
            gyro_odr: Odr::Hz1660,          // 0x8 << 4 = 0x80
        };
        assert_eq!(cfg_g4_2000.ctrl1_xl(), 0x58);
        assert_eq!(cfg_g4_2000.ctrl2_g(), 0x8C);

        let mut buf = [0u8; 14];
        buf[0..2].copy_from_slice(&64i16.to_le_bytes()); // +25.25 °C
        buf[2..4].copy_from_slice(&100i16.to_le_bytes()); // gyro X
        buf[4..6].copy_from_slice(&(-200i16).to_le_bytes()); // gyro Y
        buf[6..8].copy_from_slice(&0i16.to_le_bytes()); // gyro Z
        buf[8..10].copy_from_slice(&1_000i16.to_le_bytes()); // accel X
        buf[10..12].copy_from_slice(&(-2_000i16).to_le_bytes()); // accel Y
        buf[12..14].copy_from_slice(&8_197i16.to_le_bytes()); // accel Z

        let raw = decode_burst(buf);
        assert_eq!(
            raw,
            RawSample {
                temp: 64,
                gyro: [100, -200, 0],
                accel: [1_000, -2_000, 8_197],
            }
        );
        let scaled = scale_sample(raw, AccelRange::G4, GyroRange::Dps2000);
        assert_eq!(
            scaled,
            ImuFixedSample {
                accel_mg: [122, -244, 1_000],
                gyro_mdps: [7_000, -14_000, 0],
                temp_c_x100: 2_525,
            }
        );
    }
}
