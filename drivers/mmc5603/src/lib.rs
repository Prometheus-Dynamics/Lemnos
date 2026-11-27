//! Generic, board-agnostic MEMSIC MMC5603NJ 20-bit 3-axis AMR magnetometer and die-temperature
//! sensor driver over I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the sensor's I2C registers over `embedded-hal` (and
//! `embedded-hal-async` under `feature = "async"`). It performs pure integer fixed-point
//! conversions with zero floating-point codegen and zero steady-state allocations, and implements
//! both [`Mag3Axis`] / [`AsyncMag3Axis`] (nanotesla) and [`TempSensor`] / [`AsyncTempSensor`]
//! (hundredths of a degree Celsius).
//!
//! Register addresses (`0x00..=0x09`, `0x18`, `0x1A..=0x1D`, `0x39`), fixed 7-bit I2C address
//! (`0x30`), product ID (`0x10`), control bits (`Take_Meas_M`, `Take_Meas_T`, `Do_Set`,
//! `Do_Reset`, `Auto_SR_en`, `Cmm_freq_en`, `SW_Reset`, `BW[1:0]`, `Cmm_en`), 20-bit magnetic
//! scaling (`0.0625 mG/LSB = 6.25 nT/LSB`, midscale `524_288`), and die-temperature scaling
//! (`0.8 °C/LSB - 75 °C`) follow the MEMSIC MMC5603NJ datasheet and open-source Linux/embedded
//! MMC5603 register references.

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

/// Fixed 7-bit I2C address of the MEMSIC MMC5603NJ (`0x30`).
pub const DEFAULT_ADDRESS: u8 = 0x30;

/// Expected value read from [`reg::PRODUCT_ID`] (`0x39`).
pub const PRODUCT_ID: u8 = 0x10;

/// 20-bit unsigned zero-field offset (`2^19 = 524_288`).
pub const RAW_20BIT_MIDSCALE: i32 = 1 << 19;

/// Software-reset settle delay in milliseconds (datasheet: 20 ms for OTP reload).
const SOFT_RESET_WAIT_MS: u32 = 20;
/// SET / RESET coil discharge pulse settle time in milliseconds.
const SET_RESET_WAIT_MS: u32 = 1;
/// Bounded status-poll iterations for single-shot measurements before returning `TIMED_OUT`.
const MAX_POLL_RETRIES: u16 = 256;

/// `STATUS1` (`0x18`) bit masks.
const STATUS_OTP_READ_DONE: u8 = 1 << 4;
const STATUS_MEAS_M_DONE: u8 = 1 << 6;
const STATUS_MEAS_T_DONE: u8 = 1 << 7;

/// `CTRL0` (`0x1B`) bit masks.
const CTRL0_TM_M: u8 = 1 << 0;
const CTRL0_TM_T: u8 = 1 << 1;
const CTRL0_DO_SET: u8 = 1 << 3;
const CTRL0_DO_RESET: u8 = 1 << 4;
const CTRL0_AUTO_SR_EN: u8 = 1 << 5;
const CTRL0_CMM_FREQ_EN: u8 = 1 << 7;

/// `CTRL1` (`0x1C`) bit masks.
const CTRL1_SW_RESET: u8 = 1 << 7;

/// `CTRL2` (`0x1D`) bit masks.
const CTRL2_EN_PRD_SET: u8 = 1 << 3;
const CTRL2_CMM_EN: u8 = 1 << 4;
const CTRL2_HPOWER: u8 = 1 << 7;

/// MEMSIC MMC5603NJ 8-bit register map (MMC5603NJ datasheet).
pub mod reg {
    /// Xout `[19:12]`.
    pub const XOUT0: u8 = 0x00;
    /// Xout `[11:4]`.
    pub const XOUT1: u8 = 0x01;
    /// Yout `[19:12]`.
    pub const YOUT0: u8 = 0x02;
    /// Yout `[11:4]`.
    pub const YOUT1: u8 = 0x03;
    /// Zout `[19:12]`.
    pub const ZOUT0: u8 = 0x04;
    /// Zout `[11:4]`.
    pub const ZOUT1: u8 = 0x05;
    /// Xout `[3:0]` in bits `[7:4]`.
    pub const XOUT2: u8 = 0x06;
    /// Yout `[3:0]` in bits `[7:4]`.
    pub const YOUT2: u8 = 0x07;
    /// Zout `[3:0]` in bits `[7:4]`.
    pub const ZOUT2: u8 = 0x08;
    /// 8-bit die temperature output (`0.8 °C/LSB - 75 °C`).
    pub const TOUT: u8 = 0x09;
    /// Device status register 1 (`Meas_T_Done` bit 7, `Meas_M_Done` bit 6, `OTP_Read_Done` bit 4).
    pub const STATUS1: u8 = 0x18;
    /// Output data rate for continuous measurement mode (`1..=255`).
    pub const ODR: u8 = 0x1A;
    /// Internal control register 0 (`TM_M`, `TM_T`, `Do_Set`, `Do_Reset`, `Auto_SR_en`, `Cmm_freq_en`).
    pub const CTRL0: u8 = 0x1B;
    /// Internal control register 1 (`BW[1:0]`, `SW_Reset`).
    pub const CTRL1: u8 = 0x1C;
    /// Internal control register 2 (`Prd_set[2:0]`, `En_prd_set`, `Cmm_en`, `Hpower`).
    pub const CTRL2: u8 = 0x1D;
    /// Product ID register (always reads `0x10`).
    pub const PRODUCT_ID: u8 = 0x39;
}

/// Decimation filter bandwidth / measurement duration (`CTRL1` bits `[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Bandwidth {
    /// 6.6 ms measurement time (`BW = 0b00`, lowest noise).
    #[default]
    Ms6_6 = 0x00,
    /// 3.5 ms measurement time (`BW = 0b01`).
    Ms3_5 = 0x01,
    /// 2.0 ms measurement time (`BW = 0b10`).
    Ms2_0 = 0x02,
    /// 1.2 ms measurement time (`BW = 0b11`, highest ODR).
    Ms1_2 = 0x03,
}

/// Decoded `STATUS1` (`0x18`) flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusFlags(pub u8);

impl StatusFlags {
    /// Bit 6: a triggered magnetic measurement has completed.
    pub const fn mag_ready(self) -> bool {
        (self.0 & STATUS_MEAS_M_DONE) != 0
    }

    /// Bit 7: a triggered temperature measurement has completed.
    pub const fn temp_ready(self) -> bool {
        (self.0 & STATUS_MEAS_T_DONE) != 0
    }

    /// Bit 4: internal OTP memory read completed cleanly after power-on / reset.
    pub const fn otp_read_done(self) -> bool {
        (self.0 & STATUS_OTP_READ_DONE) != 0
    }
}

/// Initialization settings passed to [`Mmc5603::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Measurement filter bandwidth (`CTRL1[1:0]`).
    pub bandwidth: Bandwidth,
    /// Enable automatic SET/RESET degaussing (`CTRL0.Auto_SR_en`).
    pub auto_set_reset: bool,
    /// Optional continuous measurement mode output data rate (`Some(odr)` with `odr >= 1`
    /// enables continuous mode in `ODR` / `CTRL0` / `CTRL2`; `None` uses single-shot mode).
    pub continuous_odr: Option<u8>,
    /// Enable high-power 1000 Hz ODR boost (`CTRL2.Hpower`, only effective in continuous mode
    /// with `Bandwidth::Ms1_2` and `continuous_odr == Some(255)`).
    pub high_power: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            bandwidth: Bandwidth::Ms6_6,
            auto_set_reset: true,
            continuous_odr: None,
            high_power: false,
        }
    }
}

/// Decodes the 9-byte magnetic burst (`0x00..=0x08`) into unsigned 20-bit `[x, y, z]` counts.
pub const fn decode_raw_20bit(buf: [u8; 9]) -> [u32; 3] {
    let x = ((buf[0] as u32) << 12) | ((buf[1] as u32) << 4) | ((buf[6] as u32) >> 4);
    let y = ((buf[2] as u32) << 12) | ((buf[3] as u32) << 4) | ((buf[7] as u32) >> 4);
    let z = ((buf[4] as u32) << 12) | ((buf[5] as u32) << 4) | ((buf[8] as u32) >> 4);
    [x, y, z]
}

/// Converts a single 20-bit unsigned MMC5603 axis count (`0..=1_048_575`, midscale `524_288`)
/// to signed nanotesla (`nT`, `1 LSB = 0.0625 mG = 6.25 nT = 25 / 4 nT`) using pure 32-bit math.
pub const fn raw_20bit_to_nt(raw: u32) -> i32 {
    let delta = (raw & 0x000F_FFFF) as i32 - RAW_20BIT_MIDSCALE;
    let scaled = delta * 25;
    if scaled >= 0 {
        (scaled + 2) / 4
    } else {
        (scaled - 2) / 4
    }
}

/// Decodes the 9-byte magnetic burst (`0x00..=0x08`) directly into a zero-float [`MagSample`].
pub const fn decode_mag_sample(buf: [u8; 9]) -> MagSample {
    let raw = decode_raw_20bit(buf);
    MagSample {
        mag_nt: [
            raw_20bit_to_nt(raw[0]),
            raw_20bit_to_nt(raw[1]),
            raw_20bit_to_nt(raw[2]),
        ],
    }
}

/// Decodes the 8-bit `TOUT` (`0x09`) register to exact hundredths of a degree Celsius
/// (`T = raw * 0.8 - 75.0 °C` -> `raw * 80 - 7500`). Zero float, zero division.
pub const fn decode_temp_c_x100(raw: u8) -> i16 {
    (raw as i16) * 80 - 7500
}

/// Generic MEMSIC MMC5603NJ 20-bit I2C 3-axis magnetometer & temperature sensor driver.
#[derive(Debug)]
pub struct Mmc5603<I> {
    bus: I,
    address: u8,
    config: SensorConfig,
    ctrl2_cache: u8,
}

impl<I> Mmc5603<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            config: SensorConfig::default(),
            ctrl2_cache: 0,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x30`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: SensorConfig {
                bandwidth: Bandwidth::Ms6_6,
                auto_set_reset: true,
                continuous_odr: None,
                high_power: false,
            },
            ctrl2_cache: 0,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active sensor configuration.
    pub const fn config(&self) -> SensorConfig {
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

    const fn ctrl0_base(&self) -> u8 {
        if self.config.auto_set_reset {
            CTRL0_AUTO_SR_EN
        } else {
            0
        }
    }
}

impl<I: I2c> Mmc5603<I> {
    /// Reads the product ID register (`PRODUCT_ID`, `0x39`; expected `0x10`).
    pub fn product_id(&mut self) -> Result<u8> {
        self.read_reg(reg::PRODUCT_ID)
    }

    /// Non-destructively verifies that `product_id() == PRODUCT_ID` (`0x10`). Returns
    /// `NO_DEVICE` on mismatch without writing any register.
    pub fn probe(&mut self) -> Result<()> {
        if self.product_id()? != PRODUCT_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Reads `STATUS1` (`0x18`).
    pub fn read_status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg(reg::STATUS1)?))
    }

    /// Issues a software reset (`CTRL1 = 0x80`) and waits 20 ms for OTP reload.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CTRL1, CTRL1_SW_RESET)?;
        self.ctrl2_cache = 0;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Pulses the internal SET coil (`CTRL0 = Do_Set`) and waits 1 ms.
    pub fn do_set<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CTRL0, CTRL0_DO_SET)?;
        delay.delay_ms(SET_RESET_WAIT_MS);
        Ok(())
    }

    /// Pulses the internal RESET coil (`CTRL0 = Do_Reset`) and waits 1 ms.
    pub fn do_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::CTRL0, CTRL0_DO_RESET)?;
        delay.delay_ms(SET_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes the chip, runs [`soft_reset`](Self::soft_reset), configures filter bandwidth,
    /// automatic SET/RESET, and optional continuous measurement mode.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.continuous_odr == Some(0)`.
    pub fn init<D: DelayNs>(&mut self, config: SensorConfig, delay: &mut D) -> Result<()> {
        if config.continuous_odr == Some(0) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe()?;
        self.soft_reset(delay)?;
        self.config = config;

        self.write_reg(reg::CTRL1, config.bandwidth as u8)?;
        if let Some(odr) = config.continuous_odr {
            self.write_reg(reg::ODR, odr)?;
            self.write_reg(reg::CTRL0, self.ctrl0_base() | CTRL0_CMM_FREQ_EN)?;
            let mut ctrl2 = CTRL2_CMM_EN;
            if config.auto_set_reset {
                ctrl2 |= CTRL2_EN_PRD_SET;
            }
            if config.high_power {
                ctrl2 |= CTRL2_HPOWER;
            }
            self.write_reg(reg::CTRL2, ctrl2)?;
            self.ctrl2_cache = ctrl2;
        } else {
            self.write_reg(reg::CTRL2, 0x00)?;
            self.ctrl2_cache = 0;
            self.write_reg(reg::CTRL0, self.ctrl0_base())?;
        }
        Ok(())
    }

    /// Triggers one single-shot magnetic measurement (`TM_M`, plus `Auto_SR_en` if enabled).
    pub fn trigger_mag_measurement(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL0, self.ctrl0_base() | CTRL0_TM_M)
    }

    /// Triggers one single-shot die-temperature measurement (`TM_T`).
    pub fn trigger_temp_measurement(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL0, self.ctrl0_base() | CTRL0_TM_T)
    }

    /// Reads the raw 9-byte magnetic output burst (`0x00..=0x08`) as unsigned 20-bit `[x, y, z]`.
    pub fn read_raw_20bit(&mut self) -> Result<[u32; 3]> {
        let mut buf = [0u8; 9];
        self.read_burst(reg::XOUT0, &mut buf)?;
        Ok(decode_raw_20bit(buf))
    }

    /// Reads the current magnetic output registers (`0x00..=0x08`) into a [`MagSample`] without
    /// triggering a new conversion (intended for continuous mode or after polling `mag_ready()`).
    pub fn read_mag_burst(&mut self) -> Result<MagSample> {
        let mut buf = [0u8; 9];
        self.read_burst(reg::XOUT0, &mut buf)?;
        Ok(decode_mag_sample(buf))
    }

    /// Reads one coherent 3-axis magnetic sample in nanotesla (`nT`).
    ///
    /// In continuous mode, reads the latest 20-bit output burst directly. In single-shot mode,
    /// triggers a measurement and polls `STATUS1.Meas_M_Done` up to a bounded retry limit.
    pub fn read_mag_fixed(&mut self) -> Result<MagSample> {
        if self.config.continuous_odr.is_none() {
            self.trigger_mag_measurement()?;
            let mut ready = false;
            for _ in 0..MAX_POLL_RETRIES {
                if self.read_status()?.mag_ready() {
                    ready = true;
                    break;
                }
            }
            if !ready {
                return Err(Status::TIMED_OUT);
            }
        }
        self.read_mag_burst()
    }

    /// Reads the raw `TOUT` (`0x09`) register and decodes hundredths of a degree Celsius without
    /// triggering a new conversion.
    pub fn read_temp_reg_c_x100(&mut self) -> Result<i16> {
        Ok(decode_temp_c_x100(self.read_reg(reg::TOUT)?))
    }

    /// Triggers a die-temperature measurement, polls `STATUS1.Meas_T_Done`, and returns hundredths
    /// of a degree Celsius (`°C * 100`). If continuous magnetic mode is active, pauses `CMM_EN`
    /// for the temperature conversion and restores it afterwards.
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let paused_cmm = (self.ctrl2_cache & CTRL2_CMM_EN) != 0;
        if paused_cmm {
            self.write_reg(reg::CTRL2, self.ctrl2_cache & !CTRL2_CMM_EN)?;
        }
        let res = (|| {
            self.trigger_temp_measurement()?;
            let mut ready = false;
            for _ in 0..MAX_POLL_RETRIES {
                if self.read_status()?.temp_ready() {
                    ready = true;
                    break;
                }
            }
            if !ready {
                return Err(Status::TIMED_OUT);
            }
            self.read_temp_reg_c_x100()
        })();
        if paused_cmm {
            let restore = self.write_reg(reg::CTRL2, self.ctrl2_cache);
            let temp = res?;
            restore?;
            return Ok(temp);
        }
        res
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .map_err(i2c_status)
    }
}

impl<I: I2c> Mag3Axis for Mmc5603<I> {
    fn read_mag_fixed(&mut self) -> Result<MagSample> {
        Mmc5603::read_mag_fixed(self)
    }
}

impl<I: I2c> TempSensor for Mmc5603<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Mmc5603::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Mmc5603<I> {
    /// Async twin of [`product_id`](Self::product_id).
    pub async fn product_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::PRODUCT_ID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.product_id_async().await? != PRODUCT_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg_async(reg::STATUS1).await?))
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::CTRL1, CTRL1_SW_RESET).await?;
        self.ctrl2_cache = 0;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`do_set`](Self::do_set).
    pub async fn do_set_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::CTRL0, CTRL0_DO_SET).await?;
        delay.delay_ms(SET_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`do_reset`](Self::do_reset).
    pub async fn do_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::CTRL0, CTRL0_DO_RESET).await?;
        delay.delay_ms(SET_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: SensorConfig,
        delay: &mut D,
    ) -> Result<()> {
        if config.continuous_odr == Some(0) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.config = config;

        self.write_reg_async(reg::CTRL1, config.bandwidth as u8)
            .await?;
        if let Some(odr) = config.continuous_odr {
            self.write_reg_async(reg::ODR, odr).await?;
            self.write_reg_async(reg::CTRL0, self.ctrl0_base() | CTRL0_CMM_FREQ_EN)
                .await?;
            let mut ctrl2 = CTRL2_CMM_EN;
            if config.auto_set_reset {
                ctrl2 |= CTRL2_EN_PRD_SET;
            }
            if config.high_power {
                ctrl2 |= CTRL2_HPOWER;
            }
            self.write_reg_async(reg::CTRL2, ctrl2).await?;
            self.ctrl2_cache = ctrl2;
        } else {
            self.write_reg_async(reg::CTRL2, 0x00).await?;
            self.ctrl2_cache = 0;
            self.write_reg_async(reg::CTRL0, self.ctrl0_base()).await?;
        }
        Ok(())
    }

    /// Async twin of [`trigger_mag_measurement`](Self::trigger_mag_measurement).
    pub async fn trigger_mag_measurement_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL0, self.ctrl0_base() | CTRL0_TM_M)
            .await
    }

    /// Async twin of [`trigger_temp_measurement`](Self::trigger_temp_measurement).
    pub async fn trigger_temp_measurement_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL0, self.ctrl0_base() | CTRL0_TM_T)
            .await
    }

    /// Async twin of [`read_raw_20bit`](Self::read_raw_20bit).
    pub async fn read_raw_20bit_async(&mut self) -> Result<[u32; 3]> {
        let mut buf = [0u8; 9];
        self.read_burst_async(reg::XOUT0, &mut buf).await?;
        Ok(decode_raw_20bit(buf))
    }

    /// Async twin of [`read_mag_burst`](Self::read_mag_burst).
    pub async fn read_mag_burst_async(&mut self) -> Result<MagSample> {
        let mut buf = [0u8; 9];
        self.read_burst_async(reg::XOUT0, &mut buf).await?;
        Ok(decode_mag_sample(buf))
    }

    /// Async twin of [`read_mag_fixed`](Self::read_mag_fixed).
    pub async fn read_mag_fixed_async(&mut self) -> Result<MagSample> {
        if self.config.continuous_odr.is_none() {
            self.trigger_mag_measurement_async().await?;
            let mut ready = false;
            for _ in 0..MAX_POLL_RETRIES {
                if self.read_status_async().await?.mag_ready() {
                    ready = true;
                    break;
                }
            }
            if !ready {
                return Err(Status::TIMED_OUT);
            }
        }
        self.read_mag_burst_async().await
    }

    /// Async twin of [`read_temp_reg_c_x100`](Self::read_temp_reg_c_x100).
    pub async fn read_temp_reg_c_x100_async(&mut self) -> Result<i16> {
        Ok(decode_temp_c_x100(self.read_reg_async(reg::TOUT).await?))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let paused_cmm = (self.ctrl2_cache & CTRL2_CMM_EN) != 0;
        if paused_cmm {
            self.write_reg_async(reg::CTRL2, self.ctrl2_cache & !CTRL2_CMM_EN)
                .await?;
        }
        let res = async {
            self.trigger_temp_measurement_async().await?;
            let mut ready = false;
            for _ in 0..MAX_POLL_RETRIES {
                if self.read_status_async().await?.temp_ready() {
                    ready = true;
                    break;
                }
            }
            if !ready {
                return Err(Status::TIMED_OUT);
            }
            self.read_temp_reg_c_x100_async().await
        }
        .await;
        if paused_cmm {
            let restore = self.write_reg_async(reg::CTRL2, self.ctrl2_cache).await;
            let temp = res?;
            restore?;
            return Ok(temp);
        }
        res
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncMag3Axis for Mmc5603<I> {
    async fn read_mag_fixed_async(&mut self) -> Result<MagSample> {
        Mmc5603::read_mag_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Mmc5603<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Mmc5603::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_20bit_axes_and_scales_to_nanotesla() {
        // Midscale (0x80000) -> 0 nT; +8000 counts * 6.25 nT = +50_000 nT (+50.0 uT);
        // -4000 counts * 6.25 nT = -25_000 nT (-25.0 uT).
        let x: u32 = 524_288 + 8_000;
        let y: u32 = 524_288 - 4_000;
        let z: u32 = 524_288;
        let buf = [
            (x >> 12) as u8,
            ((x >> 4) & 0xFF) as u8,
            (y >> 12) as u8,
            ((y >> 4) & 0xFF) as u8,
            (z >> 12) as u8,
            ((z >> 4) & 0xFF) as u8,
            ((x & 0x0F) << 4) as u8,
            ((y & 0x0F) << 4) as u8,
            ((z & 0x0F) << 4) as u8,
        ];
        assert_eq!(decode_raw_20bit(buf), [x, y, z]);
        let sample = decode_mag_sample(buf);
        assert_eq!(sample.mag_nt, [50_000, -25_000, 0]);
        assert_eq!(sample.mag_ut_x10(), [500, -250, 0]);
    }

    #[test]
    fn decodes_die_temperature_without_floats() {
        assert_eq!(decode_temp_c_x100(0), -7500);
        assert_eq!(decode_temp_c_x100(125), 2500); // 125 * 0.8 - 75 = +25.00 C
        assert_eq!(decode_temp_c_x100(255), 12900); // 255 * 0.8 - 75 = +129.00 C
    }
}
