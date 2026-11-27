//! Generic, board-agnostic STMicroelectronics LIS3MDL 3-axis magnetometer and internal
//! die-temperature sensor driver over I2C.
//!
//! Status: `untested on board`.
//!
//! Reads coherent 6-byte little-endian magnetic bursts from `OUT_X_L..=OUT_Z_H` (`0x28..=0x2D`)
//! and 2-byte little-endian temperature bursts from `TEMP_OUT_L..=TEMP_OUT_H` (`0x2E..=0x2F`)
//! using the ST I2C sub-address auto-increment bit (`0x80`) with Block Data Update (`BDU`)
//! enabled. Converts raw signed 16-bit counts into fixed-point integer telemetry (nanotesla,
//! milligauss, hundredths of a degree Celsius, and milli-degrees Celsius) using pure 32-bit
//! integer arithmetic with zero floating-point codegen, zero 64-bit divisions, and zero
//! steady-state allocations. Implements [`Mag3Axis`] and [`TempSensor`] (and [`AsyncMag3Axis`] /
//! [`AsyncTempSensor`] under `feature = "async"`).
//!
//! Register addresses (`WHO_AM_I` = `0x0F`, `CTRL_REG1..=CTRL_REG5` = `0x20..=0x24`, `STATUS_REG`
//! = `0x27`, `OUT_X_L` = `0x28`, `TEMP_OUT_L` = `0x2E`), 7-bit I2C addresses (`0x1C` / `0x1E`),
//! device ID (`0x3D`), sub-address auto-increment (`0x80`), full-scale sensitivities (`6842`,
//! `3421`, `2281`, `1711 LSB/gauss`), performance modes, output data rates (`0.625..=80 Hz` plus
//! `FAST_ODR`), operating modes, `BDU`, and die-temperature scaling (`8 LSB/°C`, `+25 °C` offset)
//! follow the STMicroelectronics LIS3MDL Datasheet (DS10150, Rev. 4) and Linux v6.12
//! `drivers/iio/magnetometer/st_magn_core.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_mag::AsyncMag3Axis;
pub use lemnos_contract_mag::{Mag3Axis, MagSample};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address with `SDO/SA1` tied low (`0011100b`).
pub const ADDR_LOW: u8 = 0x1C;
/// 7-bit I2C address with `SDO/SA1` tied high (`0011110b`).
pub const ADDR_HIGH: u8 = 0x1E;
/// Default 7-bit I2C address (`ADDR_HIGH`, `0x1E`).
pub const DEFAULT_ADDRESS: u8 = ADDR_HIGH;
/// Expected value read from [`reg::WHO_AM_I`] (`0x0F`).
pub const WHO_AM_I_VALUE: u8 = 0x3D;
/// MSB set on the I2C sub-address byte to enable multi-byte register auto-increment.
pub const AUTO_INC_BIT: u8 = 0x80;

/// Software-reset settle delay in milliseconds (DS10150).
const SOFT_RESET_WAIT_MS: u32 = 5;

/// LIS3MDL register addresses and bit masks (DS10150 Rev. 4).
pub mod reg {
    /// Device identifier (`0x3D`).
    pub const WHO_AM_I: u8 = 0x0F;
    /// Control register 1 (`TEMP_EN[7]`, `OM[6:5]`, `DO[4:2]`, `FAST_ODR[1]`, `ST[0]`).
    pub const CTRL_REG1: u8 = 0x20;
    /// Control register 2 (`FS[6:5]`, `REBOOT[3]`, `SOFT_RST[2]`).
    pub const CTRL_REG2: u8 = 0x21;
    /// Control register 3 (`LP[5]`, `SIM[2]`, `MD[1:0]`).
    pub const CTRL_REG3: u8 = 0x22;
    /// Control register 4 (`OMZ[3:2]`, `BLE[1]`).
    pub const CTRL_REG4: u8 = 0x23;
    /// Control register 5 (`FAST_READ[7]`, `BDU[6]`).
    pub const CTRL_REG5: u8 = 0x24;
    /// Status register (`ZYXOR[7]`, `ZOR[6]`, `YOR[5]`, `XOR[4]`, `ZYXDA[3]`, `ZDA[2]`, `YDA[1]`,
    /// `XDA[0]`).
    pub const STATUS_REG: u8 = 0x27;
    /// Magnetic X-axis low byte (`OUT_X_L..=OUT_Z_H`: `0x28..=0x2D`, signed 16-bit LE).
    pub const OUT_X_L: u8 = 0x28;
    /// Die temperature low byte (`TEMP_OUT_L..=TEMP_OUT_H`: `0x2E..=0x2F`, signed 16-bit LE).
    pub const TEMP_OUT_L: u8 = 0x2E;

    /// `CTRL_REG1` bit 7 (`TEMP_EN`): enable internal die-temperature sensor.
    pub const CTRL1_TEMP_EN: u8 = 0x80;
    /// `CTRL_REG1` bit 1 (`FAST_ODR`): enable output data rates above 80 Hz.
    pub const CTRL1_FAST_ODR: u8 = 0x02;
    /// `CTRL_REG2` bit 2 (`SOFT_RST`): reset configuration and user registers.
    pub const CTRL2_SOFT_RST: u8 = 0x04;
    /// `CTRL_REG5` bit 6 (`BDU`): block data update until both LSB and MSB are read.
    pub const CTRL5_BDU: u8 = 0x40;
    /// `STATUS_REG` bit 3 (`ZYXDA`): new X-, Y-, and Z-axis magnetic data available.
    pub const STATUS_ZYXDA: u8 = 0x08;
}

/// Magnetic full-scale range (`CTRL_REG2.FS[6:5]`, DS10150 Table 3 & Table 27).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FullScale {
    /// ±4 gauss (`6842 LSB/gauss`, default).
    #[default]
    G4 = 0b00,
    /// ±8 gauss (`3421 LSB/gauss`).
    G8 = 0b01,
    /// ±12 gauss (`2281 LSB/gauss`).
    G12 = 0b10,
    /// ±16 gauss (`1711 LSB/gauss`).
    G16 = 0b11,
}

impl FullScale {
    /// Datasheet sensitivity in LSB per gauss (`6842`, `3421`, `2281`, or `1711`).
    pub const fn lsb_per_gauss(self) -> u32 {
        match self {
            Self::G4 => 6_842,
            Self::G8 => 3_421,
            Self::G12 => 2_281,
            Self::G16 => 1_711,
        }
    }
}

/// X/Y and Z-axis operative performance mode (`CTRL_REG1.OM[6:5]` and `CTRL_REG4.OMZ[3:2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PerformanceMode {
    /// Low-power mode (`0b00`).
    LowPower = 0b00,
    /// Medium-performance mode (`0b01`).
    Medium = 0b01,
    /// High-performance mode (`0b10`).
    High = 0b10,
    /// Ultra-high-performance mode (`0b11`, default).
    #[default]
    UltraHigh = 0b11,
}

/// Magnetic output data rate (`CTRL_REG1.DO[4:2]` and `CTRL_REG1.FAST_ODR[1]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Odr {
    /// 0.625 Hz (`DO = 0b000`).
    Hz0_625 = 0,
    /// 1.25 Hz (`DO = 0b001`).
    Hz1_25 = 1,
    /// 2.5 Hz (`DO = 0b010`).
    Hz2_5 = 2,
    /// 5 Hz (`DO = 0b011`).
    Hz5 = 3,
    /// 10 Hz (`DO = 0b100`).
    Hz10 = 4,
    /// 20 Hz (`DO = 0b101`).
    Hz20 = 5,
    /// 40 Hz (`DO = 0b110`).
    Hz40 = 6,
    /// 80 Hz (`DO = 0b111`, default).
    #[default]
    Hz80 = 7,
    /// Fast ODR (`FAST_ODR = 1`: 1000 / 560 / 300 / 155 Hz depending on [`PerformanceMode`]).
    Fast,
}

impl Odr {
    /// Encodes `DO[2:0]` (`CTRL_REG1[4:2]`) and `FAST_ODR` (`CTRL_REG1[1]`).
    pub const fn ctrl1_bits(self) -> u8 {
        match self {
            Self::Fast => reg::CTRL1_FAST_ODR,
            other => (other as u8) << 2,
        }
    }
}

/// Device operating mode (`CTRL_REG3.MD[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OperatingMode {
    /// Continuous-conversion mode (`0b00`, default).
    #[default]
    Continuous = 0b00,
    /// Single-conversion mode (`0b01`).
    Single = 0b01,
    /// Power-down mode (`0b11`).
    PowerDown = 0b11,
}

/// Configuration passed to [`Lis3mdl::init`].
///
/// [`Default`] selects `FullScale::G4`, `PerformanceMode::UltraHigh`, `Odr::Hz80`,
/// `OperatingMode::Continuous`, and `temp_enable = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MagConfig {
    /// Magnetic full-scale range (`CTRL_REG2.FS[6:5]`).
    pub range: FullScale,
    /// X/Y (`CTRL_REG1.OM[6:5]`) and Z (`CTRL_REG4.OMZ[3:2]`) performance mode.
    pub performance: PerformanceMode,
    /// Output data rate (`CTRL_REG1.DO[4:2]` / `FAST_ODR[1]`).
    pub odr: Odr,
    /// Operating mode (`CTRL_REG3.MD[1:0]`).
    pub mode: OperatingMode,
    /// Enable internal die-temperature sensor (`CTRL_REG1.TEMP_EN[7]`).
    pub temp_enable: bool,
}

impl Default for MagConfig {
    fn default() -> Self {
        Self {
            range: FullScale::G4,
            performance: PerformanceMode::UltraHigh,
            odr: Odr::Hz80,
            mode: OperatingMode::Continuous,
            temp_enable: true,
        }
    }
}

impl MagConfig {
    /// Encodes [`reg::CTRL_REG1`] (`TEMP_EN[7] | OM[6:5] | DO[4:2] | FAST_ODR[1]`).
    pub const fn ctrl1(self) -> u8 {
        let temp = if self.temp_enable {
            reg::CTRL1_TEMP_EN
        } else {
            0
        };
        temp | ((self.performance as u8) << 5) | self.odr.ctrl1_bits()
    }

    /// Encodes [`reg::CTRL_REG2`] (`FS[6:5]`).
    pub const fn ctrl2(self) -> u8 {
        (self.range as u8) << 5
    }

    /// Encodes [`reg::CTRL_REG3`] (`MD[1:0]`).
    pub const fn ctrl3(self) -> u8 {
        self.mode as u8
    }

    /// Encodes [`reg::CTRL_REG4`] (`OMZ[3:2]`, little-endian `BLE = 0`).
    pub const fn ctrl4(self) -> u8 {
        (self.performance as u8) << 2
    }
}

/// Converts a raw signed 16-bit magnetic count to signed nanotesla (`100_000 nT = 1 gauss`) using
/// pure 32-bit unsigned arithmetic with half-away-from-zero rounding.
///
/// Maximum intermediate value: `32_768 * 100_000 + 3_421 = 3_276_803_421 < u32::MAX`.
pub const fn raw_mag_to_nt(raw: i16, range: FullScale) -> i32 {
    let mag = (raw as i32).unsigned_abs();
    let div = range.lsb_per_gauss();
    let nt = (mag * 100_000 + (div >> 1)) / div;
    if raw < 0 { -(nt as i32) } else { nt as i32 }
}

/// Converts a raw signed 16-bit magnetic count to signed milligauss (`1_000 mG = 1 gauss`) using
/// pure 32-bit unsigned arithmetic with half-away-from-zero rounding.
///
/// Maximum intermediate value: `32_768 * 1_000 + 3_421 = 32_771_421 < u32::MAX`.
pub const fn raw_mag_to_mgauss(raw: i16, range: FullScale) -> i32 {
    let mag = (raw as i32).unsigned_abs();
    let div = range.lsb_per_gauss();
    let mg = (mag * 1_000 + (div >> 1)) / div;
    if raw < 0 { -(mg as i32) } else { mg as i32 }
}

/// Converts a raw signed 16-bit die-temperature count to hundredths of a degree Celsius
/// (`2500` = `+25.00 °C`) using pure 32-bit nearest-integer arithmetic.
///
/// Datasheet formula: `25.0 °C + raw / 8`. In `°C * 100`: `100 / 8 = 25 / 2` exact.
/// Saturates to `i16::MIN..=i16::MAX` for out-of-range raw inputs.
pub const fn raw_temp_to_c_x100(raw: i16) -> i16 {
    let num = (raw as i32) * 25;
    let delta = if num >= 0 {
        (num + 1) / 2
    } else {
        (num - 1) / 2
    };
    let c_x100 = 2_500 + delta;
    if c_x100 > i16::MAX as i32 {
        i16::MAX
    } else if c_x100 < i16::MIN as i32 {
        i16::MIN
    } else {
        c_x100 as i16
    }
}

/// Converts a raw signed 16-bit die-temperature count to milli-degrees Celsius
/// (`25_000` = `+25.000 °C`) using exact 32-bit integer arithmetic (`125 m°C/LSB`).
pub const fn raw_temp_to_mc(raw: i16) -> i32 {
    25_000 + (raw as i32) * 125
}

/// Decodes a 6-byte little-endian magnetic burst (`OUT_X_L..=OUT_Z_H`) into signed `[x, y, z]`
/// counts.
pub const fn decode_mag_burst(buf: [u8; 6]) -> [i16; 3] {
    [
        i16::from_le_bytes([buf[0], buf[1]]),
        i16::from_le_bytes([buf[2], buf[3]]),
        i16::from_le_bytes([buf[4], buf[5]]),
    ]
}

/// Generic STMicroelectronics LIS3MDL 3-axis I2C magnetometer & die-temperature sensor driver.
#[derive(Debug)]
pub struct Lis3mdl<I> {
    bus: I,
    address: u8,
    config: MagConfig,
}

impl<I> Lis3mdl<I> {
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
            config: MagConfig::default(),
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1E`) with default cached configuration
    /// (`G4`, `UltraHigh`, `Hz80`, `Continuous`, `temp_enable = true`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: MagConfig {
                range: FullScale::G4,
                performance: PerformanceMode::UltraHigh,
                odr: Odr::Hz80,
                mode: OperatingMode::Continuous,
                temp_enable: true,
            },
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active cached [`MagConfig`].
    pub const fn config(&self) -> MagConfig {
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

impl<I: I2c> Lis3mdl<I> {
    /// Reads [`reg::WHO_AM_I`] (`0x0F`) and verifies it equals [`WHO_AM_I_VALUE`] (`0x3D`).
    ///
    /// Returns `Status::NO_DEVICE` if the reported ID does not match.
    pub fn probe(&mut self) -> Result<()> {
        let id = self.read_reg(reg::WHO_AM_I)?;
        if id != WHO_AM_I_VALUE {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Triggers a software reset (`CTRL_REG2 = SOFT_RST`) and waits 5 ms for registers to settle.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CTRL_REG2, reg::CTRL2_SOFT_RST)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes `WHO_AM_I` (`0x3D`), soft-resets the sensor, enables Block Data Update (`BDU`) in
    /// `CTRL_REG5`, writes `CTRL_REG1`, `CTRL_REG2`, `CTRL_REG4`, and `CTRL_REG3`, and caches
    /// `config`.
    ///
    /// Returns `Status::NO_DEVICE` on ID mismatch without modifying any configuration register.
    pub fn init<D: DelayNs>(&mut self, config: MagConfig, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_reg(reg::CTRL_REG5, reg::CTRL5_BDU)?;
        self.write_reg(reg::CTRL_REG1, config.ctrl1())?;
        self.write_reg(reg::CTRL_REG2, config.ctrl2())?;
        self.write_reg(reg::CTRL_REG4, config.ctrl4())?;
        self.write_reg(reg::CTRL_REG3, config.ctrl3())?;
        self.config = config;
        Ok(())
    }

    /// Places the magnetometer into power-down mode (`CTRL_REG3 = OperatingMode::PowerDown`).
    pub fn set_power_down(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL_REG3, OperatingMode::PowerDown as u8)
    }

    /// Returns `true` when [`reg::STATUS_REG`] reports new X-, Y-, and Z-axis data (`ZYXDA`).
    pub fn data_ready(&mut self) -> Result<bool> {
        let status = self.read_reg(reg::STATUS_REG)?;
        Ok((status & reg::STATUS_ZYXDA) != 0)
    }

    /// Reads raw signed 16-bit `[x, y, z]` counts in a 6-byte little-endian auto-increment burst
    /// starting at `reg::OUT_X_L | AUTO_INC_BIT` (`0xA8`).
    pub fn read_raw(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst_auto_inc(reg::OUT_X_L, &mut buf)?;
        Ok(decode_mag_burst(buf))
    }

    /// Reads one coherent 3-axis magnetic sample in nanotesla (`nT`) using the cached full-scale
    /// range.
    pub fn read_mag_fixed(&mut self) -> Result<MagSample> {
        let raw = self.read_raw()?;
        let range = self.config.range;
        Ok(MagSample {
            mag_nt: [
                raw_mag_to_nt(raw[0], range),
                raw_mag_to_nt(raw[1], range),
                raw_mag_to_nt(raw[2], range),
            ],
        })
    }

    /// Reads one coherent 3-axis magnetic sample in milligauss (`mG`) using the cached full-scale
    /// range.
    pub fn read_mag_mgauss(&mut self) -> Result<[i32; 3]> {
        let raw = self.read_raw()?;
        let range = self.config.range;
        Ok([
            raw_mag_to_mgauss(raw[0], range),
            raw_mag_to_mgauss(raw[1], range),
            raw_mag_to_mgauss(raw[2], range),
        ])
    }

    /// Reads the internal die temperature in hundredths of a degree Celsius (`°C * 100`) via a
    /// 2-byte little-endian auto-increment burst starting at `reg::TEMP_OUT_L | AUTO_INC_BIT`.
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_c_x100(raw))
    }

    /// Reads the internal die temperature in milli-degrees Celsius (`m°C`) via a 2-byte
    /// little-endian auto-increment burst starting at `reg::TEMP_OUT_L | AUTO_INC_BIT`.
    pub fn read_temp_mc(&mut self) -> Result<i32> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_mc(raw))
    }

    fn read_temp_raw(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_auto_inc(reg::TEMP_OUT_L, &mut buf)?;
        Ok(i16::from_le_bytes(buf))
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut out)
            .map_err(i2c_status)?;
        Ok(out[0])
    }

    fn read_burst_auto_inc(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start | AUTO_INC_BIT], buf)
            .map_err(i2c_status)
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> Mag3Axis for Lis3mdl<I> {
    fn read_mag_fixed(&mut self) -> Result<MagSample> {
        Lis3mdl::read_mag_fixed(self)
    }
}

impl<I: I2c> TempSensor for Lis3mdl<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Lis3mdl::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Lis3mdl<I> {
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
        self.write_reg_async(reg::CTRL_REG2, reg::CTRL2_SOFT_RST)
            .await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: MagConfig,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_reg_async(reg::CTRL_REG5, reg::CTRL5_BDU).await?;
        self.write_reg_async(reg::CTRL_REG1, config.ctrl1()).await?;
        self.write_reg_async(reg::CTRL_REG2, config.ctrl2()).await?;
        self.write_reg_async(reg::CTRL_REG4, config.ctrl4()).await?;
        self.write_reg_async(reg::CTRL_REG3, config.ctrl3()).await?;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG3, OperatingMode::PowerDown as u8)
            .await
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<bool> {
        let status = self.read_reg_async(reg::STATUS_REG).await?;
        Ok((status & reg::STATUS_ZYXDA) != 0)
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst_auto_inc_async(reg::OUT_X_L, &mut buf)
            .await?;
        Ok(decode_mag_burst(buf))
    }

    /// Async twin of [`read_mag_fixed`](Self::read_mag_fixed).
    pub async fn read_mag_fixed_async(&mut self) -> Result<MagSample> {
        let raw = self.read_raw_async().await?;
        let range = self.config.range;
        Ok(MagSample {
            mag_nt: [
                raw_mag_to_nt(raw[0], range),
                raw_mag_to_nt(raw[1], range),
                raw_mag_to_nt(raw[2], range),
            ],
        })
    }

    /// Async twin of [`read_mag_mgauss`](Self::read_mag_mgauss).
    pub async fn read_mag_mgauss_async(&mut self) -> Result<[i32; 3]> {
        let raw = self.read_raw_async().await?;
        let range = self.config.range;
        Ok([
            raw_mag_to_mgauss(raw[0], range),
            raw_mag_to_mgauss(raw[1], range),
            raw_mag_to_mgauss(raw[2], range),
        ])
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
        self.read_burst_auto_inc_async(reg::TEMP_OUT_L, &mut buf)
            .await?;
        Ok(i16::from_le_bytes(buf))
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut out)
            .await
            .map_err(i2c_status)?;
        Ok(out[0])
    }

    async fn read_burst_auto_inc_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start | AUTO_INC_BIT], buf)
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncMag3Axis for Lis3mdl<I> {
    async fn read_mag_fixed_async(&mut self) -> Result<MagSample> {
        Lis3mdl::read_mag_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Lis3mdl<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Lis3mdl::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_encodings_match_ds10150() {
        let def = MagConfig::default();
        assert_eq!(def.range, FullScale::G4);
        assert_eq!(def.performance, PerformanceMode::UltraHigh);
        assert_eq!(def.odr, Odr::Hz80);
        assert_eq!(def.mode, OperatingMode::Continuous);
        assert!(def.temp_enable);

        // CTRL_REG1: TEMP_EN(0x80) | OM=11(0x60) | DO=111(0x1C) | FAST_ODR=0 => 0xFC
        assert_eq!(def.ctrl1(), 0xFC);
        assert_eq!(def.ctrl2(), 0x00);
        assert_eq!(def.ctrl3(), 0x00);
        // CTRL_REG4: OMZ=11(0x0C) | BLE=0 => 0x0C
        assert_eq!(def.ctrl4(), 0x0C);

        let fast_cfg = MagConfig {
            range: FullScale::G16,
            performance: PerformanceMode::Medium,
            odr: Odr::Fast,
            mode: OperatingMode::Single,
            temp_enable: false,
        };
        // CTRL_REG1: TEMP_EN=0 | OM=01(0x20) | DO=000 | FAST_ODR=1(0x02) => 0x22
        assert_eq!(fast_cfg.ctrl1(), 0x22);
        // CTRL_REG2: FS=11(0x60)
        assert_eq!(fast_cfg.ctrl2(), 0x60);
        // CTRL_REG3: MD=01(0x01)
        assert_eq!(fast_cfg.ctrl3(), 0x01);
        // CTRL_REG4: OMZ=01(0x04)
        assert_eq!(fast_cfg.ctrl4(), 0x04);

        // Sweep all ODR encodings.
        assert_eq!(Odr::Hz0_625.ctrl1_bits(), 0x00);
        assert_eq!(Odr::Hz1_25.ctrl1_bits(), 0x04);
        assert_eq!(Odr::Hz2_5.ctrl1_bits(), 0x08);
        assert_eq!(Odr::Hz5.ctrl1_bits(), 0x0C);
        assert_eq!(Odr::Hz10.ctrl1_bits(), 0x10);
        assert_eq!(Odr::Hz20.ctrl1_bits(), 0x14);
        assert_eq!(Odr::Hz40.ctrl1_bits(), 0x18);
        assert_eq!(Odr::Hz80.ctrl1_bits(), 0x1C);
        assert_eq!(Odr::Fast.ctrl1_bits(), reg::CTRL1_FAST_ODR);
    }

    #[test]
    fn mag_scaling_matches_ds10150_across_all_ranges_and_extremes() {
        for (range, lsb) in [
            (FullScale::G4, 6_842u32),
            (FullScale::G8, 3_421),
            (FullScale::G12, 2_281),
            (FullScale::G16, 1_711),
        ] {
            assert_eq!(range.lsb_per_gauss(), lsb);
            assert_eq!(raw_mag_to_nt(0, range), 0);
            assert_eq!(raw_mag_to_mgauss(0, range), 0);

            // Exactly +1 gauss = +100_000 nT = +1_000 mG, and -1 gauss.
            let one_g = lsb as i16;
            assert_eq!(raw_mag_to_nt(one_g, range), 100_000);
            assert_eq!(raw_mag_to_nt(-one_g, range), -100_000);
            assert_eq!(raw_mag_to_mgauss(one_g, range), 1_000);
            assert_eq!(raw_mag_to_mgauss(-one_g, range), -1_000);
        }

        // Earth's field ~0.5 G (50_000 nT) at ±4 G: 3_421 counts.
        assert_eq!(raw_mag_to_nt(3_421, FullScale::G4), 50_000);
        assert_eq!(raw_mag_to_nt(-3_421, FullScale::G4), -50_000);
        assert_eq!(raw_mag_to_mgauss(3_421, FullScale::G4), 500);
        assert_eq!(raw_mag_to_mgauss(-3_421, FullScale::G4), -500);

        // Full-scale signed 16-bit extremes without u32/i32 overflow.
        assert_eq!(raw_mag_to_nt(i16::MIN, FullScale::G4), -478_924);
        assert_eq!(raw_mag_to_nt(i16::MAX, FullScale::G4), 478_910);
        assert_eq!(raw_mag_to_nt(i16::MIN, FullScale::G8), -957_849);
        assert_eq!(raw_mag_to_nt(i16::MAX, FullScale::G8), 957_819);
        assert_eq!(raw_mag_to_nt(i16::MIN, FullScale::G12), -1_436_563);
        assert_eq!(raw_mag_to_nt(i16::MAX, FullScale::G12), 1_436_519);
        assert_eq!(raw_mag_to_nt(i16::MIN, FullScale::G16), -1_915_137);
        assert_eq!(raw_mag_to_nt(i16::MAX, FullScale::G16), 1_915_079);

        assert_eq!(raw_mag_to_mgauss(i16::MIN, FullScale::G4), -4_789);
        assert_eq!(raw_mag_to_mgauss(i16::MAX, FullScale::G4), 4_789);
        assert_eq!(raw_mag_to_mgauss(i16::MIN, FullScale::G16), -19_151);
        assert_eq!(raw_mag_to_mgauss(i16::MAX, FullScale::G16), 19_151);
    }

    #[test]
    fn temp_scaling_matches_ds10150_without_floats() {
        assert_eq!(raw_temp_to_c_x100(0), 2_500);
        assert_eq!(raw_temp_to_mc(0), 25_000);

        // 1 LSB = 0.125 °C -> +25.125 °C rounds half-away-from-zero to +25.13 °C.
        assert_eq!(raw_temp_to_c_x100(1), 2_513);
        assert_eq!(raw_temp_to_mc(1), 25_125);
        assert_eq!(raw_temp_to_c_x100(-1), 2_487);
        assert_eq!(raw_temp_to_mc(-1), 24_875);

        // 2 LSB = 0.25 °C exact.
        assert_eq!(raw_temp_to_c_x100(2), 2_525);
        assert_eq!(raw_temp_to_mc(2), 25_250);
        assert_eq!(raw_temp_to_c_x100(-2), 2_475);
        assert_eq!(raw_temp_to_mc(-2), 24_750);

        // Operating temperature endpoints: -40.00 °C (-520 LSB) and +85.00 °C (+480 LSB).
        assert_eq!(raw_temp_to_c_x100(-200), 0);
        assert_eq!(raw_temp_to_mc(-200), 0);
        assert_eq!(raw_temp_to_c_x100(-520), -4_000);
        assert_eq!(raw_temp_to_mc(-520), -40_000);
        assert_eq!(raw_temp_to_c_x100(480), 8_500);
        assert_eq!(raw_temp_to_mc(480), 85_000);

        // Extreme raw inputs saturate cleanly in i16 without overflow.
        assert_eq!(raw_temp_to_c_x100(i16::MAX), i16::MAX);
        assert_eq!(raw_temp_to_c_x100(i16::MIN), i16::MIN);
        assert_eq!(raw_temp_to_mc(i16::MAX), 4_120_875);
        assert_eq!(raw_temp_to_mc(i16::MIN), -4_071_000);
    }

    #[test]
    fn decodes_le_mag_burst() {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&6_842i16.to_le_bytes());
        buf[2..4].copy_from_slice(&(-3_421i16).to_le_bytes());
        buf[4..6].copy_from_slice(&i16::MIN.to_le_bytes());
        assert_eq!(decode_mag_burst(buf), [6_842, -3_421, i16::MIN]);
    }
}
