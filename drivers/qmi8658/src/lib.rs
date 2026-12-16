//! Generic, board-agnostic QST QMI8658-family 6-axis IMU (3-axis accelerometer, 3-axis gyroscope,
//! and internal temperature sensor) over I2C, implementing [`Accelerometer`] (`accelerometer/1`,
//! m/s²) and [`Gyroscope`] (`gyroscope/1`, rad/s).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the IMU over an embedded-hal 1.0 [`I2c`] bus. Pin maps, bus clocks,
//! pull-ups and board mounting transforms belong to the board crate. Without FIFO support,
//! [`Accelerometer::read_batch`], [`Gyroscope::read_batch`] and their `read_batch_stamped`
//! counterparts return `NOT_SUPPORTED`, as required by both contracts.
//!
//! Register addresses, bitfields, chip ID (`0x05`), full-scale sensitivities, output data rates,
//! Q8.8 temperature scaling (`1/256 °C/LSB`) and soft-reset timing (`RESET = 0xB0`, 15 ms max)
//! follow the QST QMI8658A / QMI8658C datasheets.

#![no_std]

use core::f32::consts::PI;
use lemnos_axis_cal::{Correction, Sensor};
use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

pub use lemnos_contract_accelerometer::Accelerometer;
pub use lemnos_contract_gyroscope::Gyroscope;
#[cfg(feature = "async")]
pub use lemnos_contract_imu::AsyncImu6Dof;
pub use lemnos_contract_imu::{Imu6Dof, ImuFixedSample};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status, Vector3};

/// Standard gravity in m/s², for converting `g` to m/s².
const STANDARD_GRAVITY: f32 = 9.806_65;
/// Radians per degree, for converting deg/s to rad/s.
const DEG_TO_RAD: f32 = PI / 180.0;

/// 7-bit I2C address with `SA0` tied low.
pub const ADDR_LOW: u8 = 0x6A;
/// 7-bit I2C address with `SA0` tied high.
pub const ADDR_HIGH: u8 = 0x6B;
/// Default 7-bit I2C address (`ADDR_HIGH`).
pub const DEFAULT_ADDRESS: u8 = ADDR_HIGH;

/// Expected value read from [`reg::WHO_AM_I`].
pub const WHO_AM_I_ID: u8 = 0x05;

/// Value written to [`reg::RESET`] to trigger a software reset.
const SOFT_RESET_CMD: u8 = 0xB0;
/// Maximum software reset settle time per QMI8658 datasheet, in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 15;

/// `CTRL1` value for I2C operation: `ADDR_AI` (bit 6, address auto-increment) enabled and
/// `SPI_BE` (bit 5, reset default) preserved; oscillator enabled (`SensorDisable = 0`).
const CTRL1_ADDR_AI: u8 = 0x60;

/// `CTRL7` enable bits.
const CTRL7_AEN: u8 = 1 << 0;
const CTRL7_GEN: u8 = 1 << 1;

/// `STATUS0` data-available bits.
const STATUS0_ADA: u8 = 1 << 0;
const STATUS0_GDA: u8 = 1 << 1;

/// QST QMI8658 register map (QMI8658A / QMI8658C datasheet).
pub mod reg {
    /// Device identifier (`0x05`).
    pub const WHO_AM_I: u8 = 0x00;
    /// Silicon revision identifier.
    pub const REVISION_ID: u8 = 0x01;
    /// Serial interface and oscillator control.
    pub const CTRL1: u8 = 0x02;
    /// Accelerometer full-scale range and output data rate.
    pub const CTRL2: u8 = 0x03;
    /// Gyroscope full-scale range and output data rate.
    pub const CTRL3: u8 = 0x04;
    /// Low-pass filter and DSP processing settings.
    pub const CTRL5: u8 = 0x06;
    /// Sensor enable register (`aEN`, `gEN`).
    pub const CTRL7: u8 = 0x08;
    /// Output data availability status (`aDA`, `gDA`).
    pub const STATUS0: u8 = 0x2E;
    /// Internal temperature low byte (Q8.8 signed, `TEMP_L` at `0x33`, `TEMP_H` at `0x34`).
    pub const TEMP_L: u8 = 0x33;
    /// Accelerometer X-axis low byte (`AX_L..=AZ_H`: `0x35..=0x3A`, little-endian signed 16-bit).
    pub const AX_L: u8 = 0x35;
    /// Gyroscope X-axis low byte (`GX_L..=GZ_H`: `0x3B..=0x40`, little-endian signed 16-bit).
    pub const GX_L: u8 = 0x3B;
    /// Software reset register (write `0xB0`).
    pub const RESET: u8 = 0x60;
}

/// Accelerometer full-scale range (`CTRL2` bits `[6:4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AccelRange {
    /// ±2 g (16,384 LSB/g).
    G2 = 0,
    /// ±4 g (8,192 LSB/g).
    G4 = 1,
    /// ±8 g (4,096 LSB/g).
    #[default]
    G8 = 2,
    /// ±16 g (2,048 LSB/g).
    G16 = 3,
}

impl AccelRange {
    /// Sensitivity in LSB per `g` (QMI8658 datasheet).
    pub const fn lsb_per_g(self) -> f32 {
        match self {
            Self::G2 => 16_384.0,
            Self::G4 => 8_192.0,
            Self::G8 => 4_096.0,
            Self::G16 => 2_048.0,
        }
    }

    /// Exact integer sensitivity in LSB per `g` for zero-float fixed-point scaling.
    pub const fn lsb_per_g_int(self) -> i32 {
        1i32 << self.lsb_shift()
    }

    /// Exact power-of-two shift (`log2(lsb_per_g_int)`) for single-cycle fixed-point scaling.
    pub const fn lsb_shift(self) -> u32 {
        match self {
            Self::G2 => 14,
            Self::G4 => 13,
            Self::G8 => 12,
            Self::G16 => 11,
        }
    }

    /// Conversion scale from one signed 16-bit count to m/s².
    pub const fn mps2_per_lsb(self) -> f32 {
        STANDARD_GRAVITY / self.lsb_per_g()
    }
}

/// Gyroscope full-scale range (`CTRL3` bits `[6:4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum GyroRange {
    /// ±16 deg/s (2,048 LSB/dps).
    Dps16 = 0,
    /// ±32 deg/s (1,024 LSB/dps).
    Dps32 = 1,
    /// ±64 deg/s (512 LSB/dps).
    Dps64 = 2,
    /// ±128 deg/s (256 LSB/dps).
    Dps128 = 3,
    /// ±256 deg/s (128 LSB/dps).
    Dps256 = 4,
    /// ±512 deg/s (64 LSB/dps).
    #[default]
    Dps512 = 5,
    /// ±1024 deg/s (32 LSB/dps).
    Dps1024 = 6,
    /// ±2048 deg/s (16 LSB/dps).
    Dps2048 = 7,
}

impl GyroRange {
    /// Sensitivity in LSB per deg/s (QMI8658 datasheet).
    pub const fn lsb_per_dps(self) -> f32 {
        match self {
            Self::Dps16 => 2_048.0,
            Self::Dps32 => 1_024.0,
            Self::Dps64 => 512.0,
            Self::Dps128 => 256.0,
            Self::Dps256 => 128.0,
            Self::Dps512 => 64.0,
            Self::Dps1024 => 32.0,
            Self::Dps2048 => 16.0,
        }
    }

    /// Exact integer sensitivity in LSB per deg/s for zero-float fixed-point scaling.
    pub const fn lsb_per_dps_int(self) -> i32 {
        1i32 << self.lsb_shift()
    }

    /// Exact power-of-two shift (`log2(lsb_per_dps_int)`) for single-cycle fixed-point scaling.
    pub const fn lsb_shift(self) -> u32 {
        match self {
            Self::Dps16 => 11,
            Self::Dps32 => 10,
            Self::Dps64 => 9,
            Self::Dps128 => 8,
            Self::Dps256 => 7,
            Self::Dps512 => 6,
            Self::Dps1024 => 5,
            Self::Dps2048 => 4,
        }
    }

    /// Conversion scale from one signed 16-bit count to rad/s.
    pub const fn rads_per_lsb(self) -> f32 {
        DEG_TO_RAD / self.lsb_per_dps()
    }
}

/// Output data rate in normal 6DOF mode (`CTRL2`/`CTRL3` bits `[3:0]`).
///
/// Nominal frequencies are shown; actual internal clock scaling on QMI8658C divides from ~7174 Hz
/// (for example `Hz1000` runs at ~896.8 Hz, `Hz250` at ~224.2 Hz).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Odr {
    /// Nominal 8000 Hz.
    Hz8000 = 0x00,
    /// Nominal 4000 Hz.
    Hz4000 = 0x01,
    /// Nominal 2000 Hz.
    Hz2000 = 0x02,
    /// Nominal 1000 Hz.
    Hz1000 = 0x03,
    /// Nominal 500 Hz.
    Hz500 = 0x04,
    /// Nominal 250 Hz.
    #[default]
    Hz250 = 0x05,
    /// Nominal 125 Hz.
    Hz125 = 0x06,
    /// Nominal 62.5 Hz.
    Hz62_5 = 0x07,
    /// Nominal 31.25 Hz.
    Hz31_25 = 0x08,
}

/// Configuration for a [`Qmi8658`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImuConfig {
    /// 7-bit I2C address (`0x08..=0x77`, typically [`ADDR_HIGH`] `0x6B` or [`ADDR_LOW`] `0x6A`).
    pub address: u8,
    /// Accelerometer full-scale range.
    pub accel_range: AccelRange,
    /// Accelerometer output data rate.
    pub accel_odr: Odr,
    /// Gyroscope full-scale range.
    pub gyro_range: GyroRange,
    /// Gyroscope output data rate.
    pub gyro_odr: Odr,
    /// Raw `CTRL5` DSP / low-pass filter setting (`0x00` disables LPF).
    pub ctrl5: u8,
    /// Whether to enable the accelerometer in `CTRL7`.
    pub enable_accel: bool,
    /// Whether to enable the gyroscope in `CTRL7`.
    pub enable_gyro: bool,
}

impl Default for ImuConfig {
    fn default() -> Self {
        Self::new(DEFAULT_ADDRESS)
    }
}

impl ImuConfig {
    /// Default configuration at `address`: ±8 g / 250 Hz accelerometer, ±512 deg/s / 250 Hz
    /// gyroscope, LPF off, both sensors enabled.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            accel_range: AccelRange::G8,
            accel_odr: Odr::Hz250,
            gyro_range: GyroRange::Dps512,
            gyro_odr: Odr::Hz250,
            ctrl5: 0x00,
            enable_accel: true,
            enable_gyro: true,
        }
    }

    /// Sets accelerometer range and output data rate.
    pub const fn with_accel(mut self, range: AccelRange, odr: Odr) -> Self {
        self.accel_range = range;
        self.accel_odr = odr;
        self
    }

    /// Sets gyroscope range and output data rate.
    pub const fn with_gyro(mut self, range: GyroRange, odr: Odr) -> Self {
        self.gyro_range = range;
        self.gyro_odr = odr;
        self
    }

    /// Sets the raw `CTRL5` low-pass filter register value.
    pub const fn with_ctrl5(mut self, ctrl5: u8) -> Self {
        self.ctrl5 = ctrl5;
        self
    }

    /// Selects which sensors `init` enables in `CTRL7`.
    pub const fn with_enabled(mut self, accel: bool, gyro: bool) -> Self {
        self.enable_accel = accel;
        self.enable_gyro = gyro;
        self
    }

    /// Whether the 7-bit I2C address is valid (not a reserved 7-bit address).
    pub const fn is_valid(&self) -> bool {
        self.address >= 0x08 && self.address <= 0x77
    }

    /// Encoded `CTRL2` register byte (`aFS[6:4] | aODR[3:0]`).
    pub const fn ctrl2(&self) -> u8 {
        ((self.accel_range as u8) << 4) | (self.accel_odr as u8)
    }

    /// Encoded `CTRL3` register byte (`gFS[6:4] | gODR[3:0]`).
    pub const fn ctrl3(&self) -> u8 {
        ((self.gyro_range as u8) << 4) | (self.gyro_odr as u8)
    }

    /// Encoded `CTRL7` register byte (`aEN | gEN`).
    pub const fn ctrl7(&self) -> u8 {
        let mut value = 0u8;
        if self.enable_accel {
            value |= CTRL7_AEN;
        }
        if self.enable_gyro {
            value |= CTRL7_GEN;
        }
        value
    }
}

/// New-data flags decoded from [`reg::STATUS0`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DataReady {
    /// New accelerometer sample available (`aDA`).
    pub accel: bool,
    /// New gyroscope sample available (`gDA`).
    pub gyro: bool,
}

/// Raw signed 16-bit counts read in one 12-byte burst from [`reg::AX_L`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawSample {
    /// Raw accelerometer `[x, y, z]` counts.
    pub accel: [i16; 3],
    /// Raw gyroscope `[x, y, z]` counts.
    pub gyro: [i16; 3],
}

/// One coherent 6-axis reading in SI units.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ImuSample {
    /// Linear acceleration in m/s².
    pub accel: Vector3,
    /// Angular rate in rad/s.
    pub gyro: Vector3,
}

/// One coherent 6-axis + die-temperature reading in pure integer fixed-point units (zero float
/// codegen on soft-float targets).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FixedSample {
    /// Linear acceleration `[x, y, z]` in milli-g (`1000` = `1.000 g`).
    pub accel_mg: [i32; 3],
    /// Angular rate `[x, y, z]` in milli-degrees per second (`1000` = `1.000 deg/s`).
    pub gyro_mdps: [i32; 3],
    /// Internal die temperature in tenths of a degree Celsius (`255` = `25.5 °C`).
    pub temp_c_x10: i16,
}

/// Generic QST QMI8658-family 6-axis I2C IMU driver.
#[derive(Debug)]
pub struct Qmi8658<I> {
    bus: I,
    config: ImuConfig,
    /// The unit's calibrations (`lemnos-axis-cal`), which the SI reads go through.
    accel_cal: Option<Correction>,
    gyro_cal: Option<Correction>,
}

impl<I> Qmi8658<I> {
    /// Creates a driver on `bus` with `config` without touching hardware yet.
    ///
    /// Call [`init`](Self::init) before reading samples. Returns `INVALID_ARGUMENT` if
    /// `config.address` is not a valid 7-bit I2C address (`0x08..=0x77`).
    pub fn new(bus: I, config: ImuConfig) -> Result<Self> {
        if !config.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            config,
            accel_cal: None,
            gyro_cal: None,
        })
    }

    /// Sets or clears the unit's calibration of `sensor`. The SI reads (`read_accel`, `read_gyro`,
    /// `read_sample` and their async twins, and the contracts) go through it; the raw counts and
    /// the fixed-point reads do not. A magnetometer's calibration has nothing to apply to here.
    pub fn set_calibration(&mut self, sensor: Sensor, calibration: Option<Correction>) {
        match sensor {
            Sensor::Accel => self.accel_cal = calibration,
            Sensor::Gyro => self.gyro_cal = calibration,
            Sensor::Mag => {}
        }
    }

    /// The id of the unit's calibration of `sensor`: 0 for none.
    pub fn calibration_id(&self, sensor: Sensor) -> u32 {
        match sensor {
            Sensor::Accel => lemnos_axis_cal::id_of(self.accel_cal.as_ref()),
            Sensor::Gyro => lemnos_axis_cal::id_of(self.gyro_cal.as_ref()),
            Sensor::Mag => lemnos_axis_cal::UNCALIBRATED,
        }
    }

    /// Accelerometer counts in m/s², through the unit's calibration.
    fn accel_si(&self, raw: [i16; 3]) -> Vector3 {
        calibrated(
            self.accel_cal.as_ref(),
            scale_axes(raw, self.config.accel_range.mps2_per_lsb()),
        )
    }

    /// Gyroscope counts in rad/s, through the unit's calibration.
    fn gyro_si(&self, raw: [i16; 3]) -> Vector3 {
        calibrated(
            self.gyro_cal.as_ref(),
            scale_axes(raw, self.config.gyro_range.rads_per_lsb()),
        )
    }

    /// The current IMU configuration.
    pub const fn config(&self) -> ImuConfig {
        self.config
    }

    /// The underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// The underlying I2C bus, mutably.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Gives the I2C bus back.
    pub fn release(self) -> I {
        self.bus
    }
}

impl<I: I2c> Qmi8658<I> {
    /// Reads the `WHO_AM_I` chip identifier register (`0x00`; expected [`WHO_AM_I_ID`] = `0x05`).
    pub fn who_am_i(&mut self) -> Result<u8> {
        self.read_reg(reg::WHO_AM_I)
    }

    /// Reads the `REVISION_ID` silicon revision register (`0x01`).
    pub fn revision_id(&mut self) -> Result<u8> {
        self.read_reg(reg::REVISION_ID)
    }

    /// Triggers a software reset (`RESET = 0xB0`) and waits the datasheet settle time (15 ms).
    pub fn reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::RESET, SOFT_RESET_CMD)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Verifies `WHO_AM_I == 0x05`, resets the chip, and writes `CTRL1`, `CTRL2`, `CTRL3`,
    /// `CTRL5`, and `CTRL7`.
    ///
    /// If `WHO_AM_I` does not match [`WHO_AM_I_ID`], returns `NO_DEVICE` without writing to any
    /// register.
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        if self.who_am_i()? != WHO_AM_I_ID {
            return Err(Status::NO_DEVICE);
        }
        self.reset(delay)?;
        self.write_reg(reg::CTRL1, CTRL1_ADDR_AI)?;
        self.write_reg(reg::CTRL2, self.config.ctrl2())?;
        self.write_reg(reg::CTRL3, self.config.ctrl3())?;
        self.write_reg(reg::CTRL5, self.config.ctrl5)?;
        self.write_reg(reg::CTRL7, self.config.ctrl7())?;
        Ok(())
    }

    /// Reads `STATUS0` (`0x2E`) to check whether fresh accelerometer or gyroscope data is ready.
    pub fn data_ready(&mut self) -> Result<DataReady> {
        let status = self.read_reg(reg::STATUS0)?;
        Ok(DataReady {
            accel: status & STATUS0_ADA != 0,
            gyro: status & STATUS0_GDA != 0,
        })
    }

    /// Reads the 3-axis accelerometer registers (`0x35..=0x3A`) and converts to m/s².
    pub fn read_accel(&mut self) -> Result<Vector3> {
        let mut buf = [0u8; 6];
        self.read_burst(reg::AX_L, &mut buf)?;
        Ok(self.accel_si(decode_axes(&buf)))
    }

    /// Reads the 3-axis gyroscope registers (`0x3B..=0x40`) and converts to rad/s.
    pub fn read_gyro(&mut self) -> Result<Vector3> {
        let mut buf = [0u8; 6];
        self.read_burst(reg::GX_L, &mut buf)?;
        Ok(self.gyro_si(decode_axes(&buf)))
    }

    /// Reads all 6 axes in one 12-byte burst starting at `AX_L` (`0x35`) as raw signed counts.
    pub fn read_raw_sample(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 12];
        self.read_burst(reg::AX_L, &mut buf)?;
        let accel = decode_axes(&[buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]]);
        let gyro = decode_axes(&[buf[6], buf[7], buf[8], buf[9], buf[10], buf[11]]);
        Ok(RawSample { accel, gyro })
    }

    /// Reads all 6 axes in one 12-byte burst starting at `AX_L` (`0x35`) in SI units.
    pub fn read_sample(&mut self) -> Result<ImuSample> {
        let raw = self.read_raw_sample()?;
        Ok(ImuSample {
            accel: self.accel_si(raw.accel),
            gyro: self.gyro_si(raw.gyro),
        })
    }

    /// Reads the internal die temperature (`TEMP_L`/`TEMP_H`, `0x33..=0x34`) in degrees Celsius.
    pub fn read_temperature_c(&mut self) -> Result<f32> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::TEMP_L, &mut buf)?;
        let raw = i16::from_le_bytes(buf);
        Ok(f32::from(raw) / 256.0)
    }

    /// Reads die temperature and all 6 IMU axes in one contiguous 14-byte burst (`0x33..=0x40`)
    /// using pure integer fixed-point math (zero float codegen).
    pub fn read_fixed(&mut self) -> Result<FixedSample> {
        let mut buf = [0u8; 14];
        self.read_burst(reg::TEMP_L, &mut buf)?;
        Ok(decode_fixed_sample(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    /// Reads all 6 IMU axes in one contiguous 12-byte burst (`0x35..=0x40`, skipping die
    /// temperature) as `(accel_mg, gyro_mdps)` using pure 32-bit integer shift scaling (zero
    /// floats, zero 64-bit divisions).
    pub fn read_fixed_6dof(&mut self) -> Result<([i32; 3], [i32; 3])> {
        let mut buf = [0u8; 12];
        self.read_burst(reg::AX_L, &mut buf)?;
        Ok(decode_axes_fixed(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.config.address, &[start], buf)
            .map_err(i2c_status)
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Qmi8658<I> {
    /// Async twin of [`who_am_i`](Self::who_am_i).
    pub async fn who_am_i_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::WHO_AM_I).await
    }

    /// Async twin of [`revision_id`](Self::revision_id).
    pub async fn revision_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::REVISION_ID).await
    }

    /// Async twin of [`reset`](Self::reset).
    pub async fn reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::RESET, SOFT_RESET_CMD).await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        if self.who_am_i_async().await? != WHO_AM_I_ID {
            return Err(Status::NO_DEVICE);
        }
        self.reset_async(delay).await?;
        self.write_reg_async(reg::CTRL1, CTRL1_ADDR_AI).await?;
        self.write_reg_async(reg::CTRL2, self.config.ctrl2())
            .await?;
        self.write_reg_async(reg::CTRL3, self.config.ctrl3())
            .await?;
        self.write_reg_async(reg::CTRL5, self.config.ctrl5).await?;
        self.write_reg_async(reg::CTRL7, self.config.ctrl7())
            .await?;
        Ok(())
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<DataReady> {
        let status = self.read_reg_async(reg::STATUS0).await?;
        Ok(DataReady {
            accel: status & STATUS0_ADA != 0,
            gyro: status & STATUS0_GDA != 0,
        })
    }

    /// Async twin of [`read_accel`](Self::read_accel).
    pub async fn read_accel_async(&mut self) -> Result<Vector3> {
        let mut buf = [0u8; 6];
        self.read_burst_async(reg::AX_L, &mut buf).await?;
        Ok(self.accel_si(decode_axes(&buf)))
    }

    /// Async twin of [`read_gyro`](Self::read_gyro).
    pub async fn read_gyro_async(&mut self) -> Result<Vector3> {
        let mut buf = [0u8; 6];
        self.read_burst_async(reg::GX_L, &mut buf).await?;
        Ok(self.gyro_si(decode_axes(&buf)))
    }

    /// Async twin of [`read_raw_sample`](Self::read_raw_sample).
    pub async fn read_raw_sample_async(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 12];
        self.read_burst_async(reg::AX_L, &mut buf).await?;
        let accel = decode_axes(&[buf[0], buf[1], buf[2], buf[3], buf[4], buf[5]]);
        let gyro = decode_axes(&[buf[6], buf[7], buf[8], buf[9], buf[10], buf[11]]);
        Ok(RawSample { accel, gyro })
    }

    /// Async twin of [`read_sample`](Self::read_sample).
    pub async fn read_sample_async(&mut self) -> Result<ImuSample> {
        let raw = self.read_raw_sample_async().await?;
        Ok(ImuSample {
            accel: self.accel_si(raw.accel),
            gyro: self.gyro_si(raw.gyro),
        })
    }

    /// Async twin of [`read_temperature_c`](Self::read_temperature_c).
    pub async fn read_temperature_c_async(&mut self) -> Result<f32> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::TEMP_L, &mut buf).await?;
        let raw = i16::from_le_bytes(buf);
        Ok(f32::from(raw) / 256.0)
    }

    /// Async twin of [`read_fixed`](Self::read_fixed).
    pub async fn read_fixed_async(&mut self) -> Result<FixedSample> {
        let mut buf = [0u8; 14];
        self.read_burst_async(reg::TEMP_L, &mut buf).await?;
        Ok(decode_fixed_sample(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    /// Async twin of [`read_fixed_6dof`](Self::read_fixed_6dof).
    pub async fn read_fixed_6dof_async(&mut self) -> Result<([i32; 3], [i32; 3])> {
        let mut buf = [0u8; 12];
        self.read_burst_async(reg::AX_L, &mut buf).await?;
        Ok(decode_axes_fixed(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.config.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }

    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }
}

impl<I: I2c> Accelerometer for Qmi8658<I> {
    fn read(&mut self) -> Result<Vector3> {
        self.read_accel()
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(self.calibration_id(Sensor::Accel))
    }
}

impl<I: I2c> Gyroscope for Qmi8658<I> {
    fn read(&mut self) -> Result<Vector3> {
        self.read_gyro()
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(self.calibration_id(Sensor::Gyro))
    }
}

fn calibrated(cal: Option<&Correction>, v: Vector3) -> Vector3 {
    let [x, y, z] = lemnos_axis_cal::apply(cal, [v.x, v.y, v.z]);
    Vector3 { x, y, z }
}

fn decode_axes(bytes: &[u8; 6]) -> [i16; 3] {
    [
        i16::from_le_bytes([bytes[0], bytes[1]]),
        i16::from_le_bytes([bytes[2], bytes[3]]),
        i16::from_le_bytes([bytes[4], bytes[5]]),
    ]
}

fn scale_axes(raw: [i16; 3], scale: f32) -> Vector3 {
    Vector3 {
        x: f32::from(raw[0]) * scale,
        y: f32::from(raw[1]) * scale,
        z: f32::from(raw[2]) * scale,
    }
}

/// Half-away-from-zero signed division by `2^shift` (`shift >= 1`) in pure 32-bit arithmetic.
/// All QMI8658 sensitivities (`16..=16_384`) and Q8.8 temperature (`256`) are exact powers of two,
/// and `|i16::MIN| * 1_000 = 32_768_000 << i32::MAX`, so this avoids 64-bit arithmetic and
/// `__divdi3` libcalls on 32-bit MCUs while matching exact integer rounding bit-for-bit.
#[inline]
const fn round_shr_i32(num: i32, shift: u32) -> i32 {
    let half = 1i32 << (shift - 1);
    if num >= 0 {
        (num + half) >> shift
    } else {
        -((-num + half) >> shift)
    }
}

#[inline]
fn decode_axes_fixed(
    buf: &[u8; 12],
    accel_range: AccelRange,
    gyro_range: GyroRange,
) -> ([i32; 3], [i32; 3]) {
    let ax = i16::from_le_bytes([buf[0], buf[1]]) as i32;
    let ay = i16::from_le_bytes([buf[2], buf[3]]) as i32;
    let az = i16::from_le_bytes([buf[4], buf[5]]) as i32;
    let gx = i16::from_le_bytes([buf[6], buf[7]]) as i32;
    let gy = i16::from_le_bytes([buf[8], buf[9]]) as i32;
    let gz = i16::from_le_bytes([buf[10], buf[11]]) as i32;

    let a_shift = accel_range.lsb_shift();
    let g_shift = gyro_range.lsb_shift();
    (
        [
            round_shr_i32(ax * 1_000, a_shift),
            round_shr_i32(ay * 1_000, a_shift),
            round_shr_i32(az * 1_000, a_shift),
        ],
        [
            round_shr_i32(gx * 1_000, g_shift),
            round_shr_i32(gy * 1_000, g_shift),
            round_shr_i32(gz * 1_000, g_shift),
        ],
    )
}

fn decode_imu_fixed_sample(
    buf: &[u8; 14],
    accel_range: AccelRange,
    gyro_range: GyroRange,
) -> ImuFixedSample {
    let axes = [
        buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12],
        buf[13],
    ];
    let (accel_mg, gyro_mdps) = decode_axes_fixed(&axes, accel_range, gyro_range);
    ImuFixedSample {
        accel_mg,
        gyro_mdps,
        temp_c_x100: decode_temp_c_x100([buf[0], buf[1]]),
    }
}

fn decode_fixed_sample(
    buf: &[u8; 14],
    accel_range: AccelRange,
    gyro_range: GyroRange,
) -> FixedSample {
    let temp_raw = i16::from_le_bytes([buf[0], buf[1]]) as i32;
    let axes = [
        buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9], buf[10], buf[11], buf[12],
        buf[13],
    ];
    let (accel_mg, gyro_mdps) = decode_axes_fixed(&axes, accel_range, gyro_range);
    FixedSample {
        accel_mg,
        gyro_mdps,
        temp_c_x10: round_shr_i32(temp_raw * 10, 8) as i16,
    }
}

impl<I: I2c> Imu6Dof for Qmi8658<I> {
    fn read_imu_fixed(&mut self) -> Result<ImuFixedSample> {
        let mut buf = [0u8; 14];
        self.read_burst(reg::TEMP_L, &mut buf)?;
        Ok(decode_imu_fixed_sample(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }
}

impl<I: I2c> Qmi8658<I> {
    /// Reads the internal die temperature in hundredths of a degree Celsius (`°C * 100`,
    /// pure integer math, zero floats).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::TEMP_L, &mut buf)?;
        Ok(decode_temp_c_x100(buf))
    }
}

impl<I: I2c> TempSensor for Qmi8658<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Qmi8658::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Qmi8658<I> {
    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::TEMP_L, &mut buf).await?;
        Ok(decode_temp_c_x100(buf))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Qmi8658<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Qmi8658::read_temp_c_x100_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncImu6Dof for Qmi8658<I> {
    async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample> {
        let mut buf = [0u8; 14];
        self.read_burst_async(reg::TEMP_L, &mut buf).await?;
        Ok(decode_imu_fixed_sample(
            &buf,
            self.config.accel_range,
            self.config.gyro_range,
        ))
    }
}

const fn decode_temp_c_x100(buf: [u8; 2]) -> i16 {
    let raw = (i16::from_le_bytes(buf) as i32) * 100;
    round_shr_i32(raw, 8) as i16
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}
