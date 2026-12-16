//! Generic, board-agnostic TDK InvenSense ICM-42688-P 6-axis IMU (3-axis accelerometer, 3-axis
//! gyroscope, and internal die temperature sensor) over I2C.
//!
//! Status: `untested on board`.
//!
//! Reads coherent 14-byte big-endian bursts from Bank 0 (`TEMP_DATA1..=GYRO_DATA_Z0`,
//! `0x1D..=0x2A`) and converts raw signed 16-bit counts into fixed-point integer telemetry
//! (`accel_mg`, `gyro_mdps`, `temp_c_x100`, `temp_mc`) using pure 32-bit integer arithmetic with
//! zero floating-point codegen, zero 64-bit divisions, and zero steady-state allocations.
//! Implements [`Imu6Dof`] and [`TempSensor`] (and [`AsyncImu6Dof`] / [`AsyncTempSensor`] under
//! `feature = "async"`).
//!
//! Bank 0 register addresses, `WHO_AM_I` (`0x47`), full-scale ranges, output data rates, soft
//! reset (`DEVICE_CONFIG = 0x01`), Low-Noise 6-axis power control (`PWR_MGMT0 = 0x0F`),
//! data-ready status (`INT_STATUS` bit 3), and temperature scaling (`raw / 132.48 + 25 °C`)
//! follow the TDK InvenSense ICM-42688-P Datasheet (DS-000347, Rev. 1.8) and Linux v6.12
//! `drivers/iio/imu/inv_icm42600/`.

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

/// 7-bit I2C address with `AP_AD0` tied low.
pub const ADDR_LOW: u8 = 0x68;
/// 7-bit I2C address with `AP_AD0` tied high.
pub const ADDR_HIGH: u8 = 0x69;
/// Default 7-bit I2C address (`ADDR_LOW`, `0x68`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;
/// Expected value read from [`reg::WHO_AM_I`].
pub const WHO_AM_I_VALUE: u8 = 0x47;

/// Register bank 0 selector written to [`reg::REG_BANK_SEL`].
const BANK_0: u8 = 0x00;
/// `DEVICE_CONFIG` bit 0: trigger software reset.
const DEVICE_CONFIG_SOFT_RESET: u8 = 0x01;
/// Wait after software reset, in milliseconds (datasheet requires at least 1 ms).
const SOFT_RESET_WAIT_MS: u32 = 2;
/// `PWR_MGMT0` value enabling Low-Noise accelerometer and gyroscope (with temp sensor on).
const PWR_MGMT0_LN_6AXIS: u8 = 0x0F;
/// `PWR_MGMT0` value placing accelerometer and gyroscope in standby / off.
const PWR_MGMT0_STANDBY: u8 = 0x00;
/// Startup wait after writing `PWR_MGMT0`, in milliseconds.
const STARTUP_WAIT_MS: u32 = 1;
/// `INT_STATUS` bit 3 (`DATA_RDY_INT`): new sensor sample available.
const INT_STATUS_DATA_RDY: u8 = 0x08;

/// ICM-42688-P Bank 0 register addresses (DS-000347 Rev. 1.8).
pub mod reg {
    /// Device configuration (`SOFT_RESET_CONFIG` at bit 0).
    pub const DEVICE_CONFIG: u8 = 0x11;
    /// Interrupt pin configuration.
    pub const INT_CONFIG: u8 = 0x14;
    /// Die temperature high byte (`TEMP_DATA1..=TEMP_DATA0`: `0x1D..=0x1E`, signed 16-bit BE).
    pub const TEMP_DATA1: u8 = 0x1D;
    /// Accelerometer X-axis high byte (`ACCEL_DATA_X1..=Z0`: `0x1F..=0x24`, signed 16-bit BE).
    pub const ACCEL_DATA_X1: u8 = 0x1F;
    /// Gyroscope X-axis high byte (`GYRO_DATA_X1..=Z0`: `0x25..=0x2A`, signed 16-bit BE).
    pub const GYRO_DATA_X1: u8 = 0x25;
    /// Interrupt status flags (`DATA_RDY_INT` at bit 3 = `0x08`).
    pub const INT_STATUS: u8 = 0x2D;
    /// Power management (`ACCEL_MODE[1:0]`, `GYRO_MODE[3:2]`, `IDLE[4]`, `TEMP_DIS[5]`).
    pub const PWR_MGMT0: u8 = 0x4E;
    /// Gyroscope full-scale range (`[7:5]`) and output data rate (`[3:0]`).
    pub const GYRO_CONFIG0: u8 = 0x4F;
    /// Accelerometer full-scale range (`[7:5]`) and output data rate (`[3:0]`).
    pub const ACCEL_CONFIG0: u8 = 0x50;
    /// Gyroscope UI filter order and temperature DLPF bandwidth.
    pub const GYRO_CONFIG1: u8 = 0x51;
    /// Gyroscope and accelerometer UI filter bandwidths.
    pub const GYRO_ACCEL_CONFIG0: u8 = 0x52;
    /// Accelerometer UI filter order.
    pub const ACCEL_CONFIG1: u8 = 0x53;
    /// Device identifier (`0x47`).
    pub const WHO_AM_I: u8 = 0x75;
    /// Register bank select (`BANK_SEL[2:0]`, `0x00` = Bank 0).
    pub const REG_BANK_SEL: u8 = 0x76;
}

/// Accelerometer full-scale range (`ACCEL_CONFIG0[7:5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AccelRange {
    /// ±16 g (2,048 LSB/g, reset default).
    #[default]
    G16 = 0,
    /// ±8 g (4,096 LSB/g).
    G8 = 1,
    /// ±4 g (8,192 LSB/g).
    G4 = 2,
    /// ±2 g (16,384 LSB/g).
    G2 = 3,
}

impl AccelRange {
    /// Full-scale range in `g` (`2`, `4`, `8`, or `16`).
    pub const fn full_scale_g(self) -> i32 {
        match self {
            Self::G16 => 16,
            Self::G8 => 8,
            Self::G4 => 4,
            Self::G2 => 2,
        }
    }
}

/// Gyroscope full-scale range (`GYRO_CONFIG0[7:5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum GyroRange {
    /// ±2000 deg/s (reset default).
    #[default]
    Dps2000 = 0,
    /// ±1000 deg/s.
    Dps1000 = 1,
    /// ±500 deg/s.
    Dps500 = 2,
    /// ±250 deg/s.
    Dps250 = 3,
    /// ±125 deg/s.
    Dps125 = 4,
    /// ±62.5 deg/s.
    Dps62_5 = 5,
    /// ±31.25 deg/s.
    Dps31_25 = 6,
    /// ±15.625 deg/s.
    Dps15_625 = 7,
}

/// Output data rate (`ACCEL_CONFIG0[3:0]` and `GYRO_CONFIG0[3:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Odr {
    /// 32 kHz (Low-Noise mode).
    Hz32k = 1,
    /// 16 kHz (Low-Noise mode).
    Hz16k = 2,
    /// 8 kHz (Low-Noise mode).
    Hz8k = 3,
    /// 4 kHz (Low-Noise mode).
    Hz4k = 4,
    /// 2 kHz (Low-Noise mode).
    Hz2k = 5,
    /// 1 kHz (Low-Noise mode, reset default).
    #[default]
    Hz1k = 6,
    /// 200 Hz.
    Hz200 = 7,
    /// 100 Hz.
    Hz100 = 8,
    /// 50 Hz.
    Hz50 = 9,
    /// 25 Hz.
    Hz25 = 10,
    /// 12.5 Hz.
    Hz12_5 = 11,
    /// 500 Hz.
    Hz500 = 15,
}

/// Configuration for [`Icm42688::init`].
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
            accel_range: AccelRange::G16,
            gyro_range: GyroRange::Dps2000,
            accel_odr: Odr::Hz1k,
            gyro_odr: Odr::Hz1k,
        }
    }
}

impl ImuConfig {
    /// Encodes `ACCEL_CONFIG0` (`ACCEL_FS_SEL[7:5] | ACCEL_ODR[3:0]`).
    pub const fn accel_config0(self) -> u8 {
        ((self.accel_range as u8) << 5) | (self.accel_odr as u8)
    }

    /// Encodes `GYRO_CONFIG0` (`GYRO_FS_SEL[7:5] | GYRO_ODR[3:0]`).
    pub const fn gyro_config0(self) -> u8 {
        ((self.gyro_range as u8) << 5) | (self.gyro_odr as u8)
    }
}

/// Raw signed 16-bit counts read in one 14-byte big-endian burst starting at [`reg::TEMP_DATA1`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawSample {
    /// Raw die temperature count (`TEMP_DATA1..=TEMP_DATA0`).
    pub temp: i16,
    /// Raw accelerometer `[x, y, z]` counts (`ACCEL_DATA_X1..=Z0`).
    pub accel: [i16; 3],
    /// Raw gyroscope `[x, y, z]` counts (`GYRO_DATA_X1..=Z0`).
    pub gyro: [i16; 3],
}

/// Signed integer division rounded to nearest integer (half away from zero), for positive `den`.
const fn round_div_i32(num: i32, den: i32) -> i32 {
    let half = den / 2;
    if num >= 0 {
        (num + half) / den
    } else {
        (num - half) / den
    }
}

/// Converts a raw signed 16-bit accelerometer count to milli-g (`1000` = `1.000 g`) using pure
/// 32-bit nearest-integer arithmetic (`round(raw * full_scale_g * 1000 / 32768)`).
///
/// Maximum intermediate magnitude is `32_768 * 16_000 + 16_384 = 524_304_384 < i32::MAX`.
pub const fn raw_accel_to_mg(raw: i16, range: AccelRange) -> i32 {
    let num = (raw as i32) * (range.full_scale_g() * 1_000);
    round_div_i32(num, 32_768)
}

/// Converts a raw signed 16-bit gyroscope count to milli-degrees per second (`1000` = `1.000 dps`)
/// using pure 32-bit nearest-integer arithmetic (`round(raw * 15_625 / (1 << (8 + range)))`).
///
/// Exact across all 8 full-scale ranges (`2_000_000 / 32_768 = 15_625 / 256` at ±2000 dps,
/// halving per step down to `15_625 / 32_768` at ±15.625 dps). Maximum intermediate magnitude is
/// `32_768 * 15_625 + 16_384 = 512_016_384 < i32::MAX`.
pub const fn raw_gyro_to_mdps(raw: i16, range: GyroRange) -> i32 {
    let num = (raw as i32) * 15_625;
    let den = 1i32 << (8 + range as u32);
    round_div_i32(num, den)
}

/// Converts a raw signed 16-bit die temperature count to hundredths of a degree Celsius
/// (`2500` = `+25.00 °C`) using pure 32-bit nearest-integer arithmetic.
///
/// Datasheet formula: `raw / 132.48 + 25.0 °C`. In `°C * 100`: `10_000 / 13_248 = 625 / 828`
/// exactly. Maximum intermediate magnitude is `32_768 * 625 + 414 = 20_480_414 < i32::MAX`, and
/// the full `i16` output range (`-22_234..=+27_234`) fits in `i16`.
pub const fn raw_temp_to_c_x100(raw: i16) -> i16 {
    let delta = round_div_i32((raw as i32) * 625, 828);
    (2_500 + delta) as i16
}

/// Converts a raw signed 16-bit die temperature count to milli-degrees Celsius
/// (`25_000` = `+25.000 °C`) using pure 32-bit nearest-integer arithmetic.
///
/// Maximum intermediate magnitude is `32_768 * 6_250 + 414 = 204_800_414 < i32::MAX`.
pub const fn raw_temp_to_mc(raw: i16) -> i32 {
    let delta = round_div_i32((raw as i32) * 6_250, 828);
    25_000 + delta
}

/// Decodes a 14-byte big-endian burst starting at [`reg::TEMP_DATA1`] (`0x1D`) into a
/// [`RawSample`].
pub const fn decode_burst(buf: [u8; 14]) -> RawSample {
    RawSample {
        temp: i16::from_be_bytes([buf[0], buf[1]]),
        accel: [
            i16::from_be_bytes([buf[2], buf[3]]),
            i16::from_be_bytes([buf[4], buf[5]]),
            i16::from_be_bytes([buf[6], buf[7]]),
        ],
        gyro: [
            i16::from_be_bytes([buf[8], buf[9]]),
            i16::from_be_bytes([buf[10], buf[11]]),
            i16::from_be_bytes([buf[12], buf[13]]),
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

/// Generic TDK InvenSense ICM-42688-P 6-axis I2C IMU driver.
#[derive(Debug)]
pub struct Icm42688<I> {
    bus: I,
    address: u8,
    config: ImuConfig,
}

impl<I> Icm42688<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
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

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x68`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: ImuConfig {
                accel_range: AccelRange::G16,
                gyro_range: GyroRange::Dps2000,
                accel_odr: Odr::Hz1k,
                gyro_odr: Odr::Hz1k,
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

impl<I: I2c> Icm42688<I> {
    /// Selects Bank 0 and verifies `WHO_AM_I` (`0x75`) equals [`WHO_AM_I_VALUE`] (`0x47`).
    ///
    /// Returns `Status::NO_DEVICE` if the reported ID does not match.
    pub fn probe(&mut self) -> Result<()> {
        self.write_reg(reg::REG_BANK_SEL, BANK_0)?;
        let id = self.read_reg(reg::WHO_AM_I)?;
        if id != WHO_AM_I_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Selects Bank 0, triggers software reset (`DEVICE_CONFIG = 0x01`), and waits 2 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::REG_BANK_SEL, BANK_0)?;
        self.write_reg(reg::DEVICE_CONFIG, DEVICE_CONFIG_SOFT_RESET)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes the chip, soft-resets it, programs `ACCEL_CONFIG0` and `GYRO_CONFIG0`, enables
    /// 6-axis Low-Noise mode (`PWR_MGMT0 = 0x0F`), waits 1 ms, and caches `config`.
    ///
    /// Returns `Status::NO_DEVICE` if `WHO_AM_I` does not match `0x47`, without resetting or
    /// writing configuration registers.
    pub fn init<D: DelayNs>(&mut self, config: ImuConfig, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_reg(reg::ACCEL_CONFIG0, config.accel_config0())?;
        self.write_reg(reg::GYRO_CONFIG0, config.gyro_config0())?;
        self.write_reg(reg::PWR_MGMT0, PWR_MGMT0_LN_6AXIS)?;
        delay.delay_ms(STARTUP_WAIT_MS);
        self.config = config;
        Ok(())
    }

    /// Places both accelerometer and gyroscope in standby / off (`PWR_MGMT0 = 0x00`).
    pub fn set_standby(&mut self) -> Result<()> {
        self.write_reg(reg::PWR_MGMT0, PWR_MGMT0_STANDBY)
    }

    /// Reads `INT_STATUS` (`0x2D`) and reports whether `DATA_RDY_INT` (bit 3) is set.
    pub fn data_ready(&mut self) -> Result<bool> {
        let status = self.read_reg(reg::INT_STATUS)?;
        Ok((status & INT_STATUS_DATA_RDY) != 0)
    }

    /// Reads die temperature, accelerometer, and gyroscope in one 14-byte burst starting at
    /// [`reg::TEMP_DATA1`] (`0x1D`).
    pub fn read_raw(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 14];
        self.read_burst(reg::TEMP_DATA1, &mut buf)?;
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
        self.read_burst(reg::TEMP_DATA1, &mut buf)?;
        Ok(i16::from_be_bytes(buf))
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

impl<I: I2c> Imu6Dof for Icm42688<I> {
    fn read_imu_fixed(&mut self) -> Result<ImuFixedSample> {
        Icm42688::read_imu_fixed(self)
    }
}

impl<I: I2c> TempSensor for Icm42688<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Icm42688::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Icm42688<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::REG_BANK_SEL, BANK_0).await?;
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
        self.write_reg_async(reg::REG_BANK_SEL, BANK_0).await?;
        self.write_reg_async(reg::DEVICE_CONFIG, DEVICE_CONFIG_SOFT_RESET)
            .await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: ImuConfig,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_reg_async(reg::ACCEL_CONFIG0, config.accel_config0())
            .await?;
        self.write_reg_async(reg::GYRO_CONFIG0, config.gyro_config0())
            .await?;
        self.write_reg_async(reg::PWR_MGMT0, PWR_MGMT0_LN_6AXIS)
            .await?;
        delay.delay_ms(STARTUP_WAIT_MS).await;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`set_standby`](Self::set_standby).
    pub async fn set_standby_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::PWR_MGMT0, PWR_MGMT0_STANDBY)
            .await
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<bool> {
        let status = self.read_reg_async(reg::INT_STATUS).await?;
        Ok((status & INT_STATUS_DATA_RDY) != 0)
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<RawSample> {
        let mut buf = [0u8; 14];
        self.read_burst_async(reg::TEMP_DATA1, &mut buf).await?;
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
        self.read_burst_async(reg::TEMP_DATA1, &mut buf).await?;
        Ok(i16::from_be_bytes(buf))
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncImu6Dof for Icm42688<I> {
    async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample> {
        Icm42688::read_imu_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Icm42688<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Icm42688::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accel_scaling_exact_across_all_ranges_and_extremes() {
        assert_eq!(raw_accel_to_mg(0, AccelRange::G16), 0);
        assert_eq!(raw_accel_to_mg(2_048, AccelRange::G16), 1_000);
        assert_eq!(raw_accel_to_mg(-2_048, AccelRange::G16), -1_000);
        assert_eq!(raw_accel_to_mg(4_096, AccelRange::G8), 1_000);
        assert_eq!(raw_accel_to_mg(-4_096, AccelRange::G8), -1_000);
        assert_eq!(raw_accel_to_mg(8_192, AccelRange::G4), 1_000);
        assert_eq!(raw_accel_to_mg(-8_192, AccelRange::G4), -1_000);
        assert_eq!(raw_accel_to_mg(16_384, AccelRange::G2), 1_000);
        assert_eq!(raw_accel_to_mg(-16_384, AccelRange::G2), -1_000);

        // Full-scale endpoints without overflow.
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G16), -16_000);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G16), 16_000);
        assert_eq!(raw_accel_to_mg(i16::MIN, AccelRange::G2), -2_000);
        assert_eq!(raw_accel_to_mg(i16::MAX, AccelRange::G2), 2_000);
    }

    #[test]
    fn gyro_scaling_exact_across_all_eight_ranges_and_extremes() {
        let ranges_and_half_scale_mdps = [
            (GyroRange::Dps2000, 1_000_000),
            (GyroRange::Dps1000, 500_000),
            (GyroRange::Dps500, 250_000),
            (GyroRange::Dps250, 125_000),
            (GyroRange::Dps125, 62_500),
            (GyroRange::Dps62_5, 31_250),
            (GyroRange::Dps31_25, 15_625),
            (GyroRange::Dps15_625, 7_813), // 7812.5 rounds to 7813
        ];
        for (range, expected_half) in ranges_and_half_scale_mdps {
            assert_eq!(raw_gyro_to_mdps(0, range), 0);
            assert_eq!(raw_gyro_to_mdps(16_384, range), expected_half);
            assert_eq!(raw_gyro_to_mdps(-16_384, range), -expected_half);
        }

        // Exact full-scale negative endpoints without overflow.
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps2000), -2_000_000);
        assert_eq!(raw_gyro_to_mdps(i16::MIN, GyroRange::Dps15_625), -15_625);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps2000), 1_999_939);
        assert_eq!(raw_gyro_to_mdps(i16::MAX, GyroRange::Dps15_625), 15_625);
    }

    #[test]
    fn temperature_scaling_matches_datasheet_formula() {
        assert_eq!(raw_temp_to_c_x100(0), 2_500);
        assert_eq!(raw_temp_to_mc(0), 25_000);

        // Exact 0.00 °C point: -3312 / 132.48 = -25.00 °C exactly.
        assert_eq!(raw_temp_to_c_x100(-3_312), 0);
        assert_eq!(raw_temp_to_mc(-3_312), 0);

        // Exact +6.25 °C delta: 828 / 132.48 = +6.25 °C -> +31.25 °C.
        assert_eq!(raw_temp_to_c_x100(828), 3_125);
        assert_eq!(raw_temp_to_mc(828), 31_250);

        // +10.00 °C delta: 1325 / 132.48 = +10.00151 °C.
        assert_eq!(raw_temp_to_c_x100(1_325), 3_500);
        assert_eq!(raw_temp_to_mc(1_325), 35_002);

        // -40.00 °C (-65.00 °C delta): -8611 / 132.48 = -64.9985 °C.
        assert_eq!(raw_temp_to_c_x100(-8_611), -4_000);
        assert_eq!(raw_temp_to_mc(-8_611), -39_998);

        // Extremes fit without overflow.
        assert_eq!(raw_temp_to_c_x100(i16::MAX), 27_234);
        assert_eq!(raw_temp_to_c_x100(i16::MIN), -22_234);
        assert_eq!(raw_temp_to_mc(i16::MAX), 272_335);
        assert_eq!(raw_temp_to_mc(i16::MIN), -222_343);
    }

    #[test]
    fn config_encoding_and_burst_decoding_match_datasheet() {
        let default_cfg = ImuConfig::default();
        assert_eq!(default_cfg.accel_config0(), 0x06);
        assert_eq!(default_cfg.gyro_config0(), 0x06);

        let cfg = ImuConfig {
            accel_range: AccelRange::G4,   // 2 << 5 = 0x40
            gyro_range: GyroRange::Dps250, // 3 << 5 = 0x60
            accel_odr: Odr::Hz200,         // 7
            gyro_odr: Odr::Hz500,          // 15
        };
        assert_eq!(cfg.accel_config0(), 0x47);
        assert_eq!(cfg.gyro_config0(), 0x6F);

        let mut buf = [0u8; 14];
        buf[0..2].copy_from_slice(&828i16.to_be_bytes());
        buf[2..4].copy_from_slice(&8_192i16.to_be_bytes());
        buf[4..6].copy_from_slice(&(-4_096i16).to_be_bytes());
        buf[6..8].copy_from_slice(&0i16.to_be_bytes());
        buf[8..10].copy_from_slice(&16_384i16.to_be_bytes());
        buf[10..12].copy_from_slice(&(-16_384i16).to_be_bytes());
        buf[12..14].copy_from_slice(&0i16.to_be_bytes());

        let raw = decode_burst(buf);
        assert_eq!(
            raw,
            RawSample {
                temp: 828,
                accel: [8_192, -4_096, 0],
                gyro: [16_384, -16_384, 0],
            }
        );
        let scaled = scale_sample(raw, cfg.accel_range, cfg.gyro_range);
        assert_eq!(
            scaled,
            ImuFixedSample {
                accel_mg: [1_000, -500, 0],
                gyro_mdps: [125_000, -125_000, 0],
                temp_c_x100: 3_125,
            }
        );
    }
}
