//! Generic, board-agnostic Bosch Sensortec BME280 combined temperature, relative humidity, and
//! barometric pressure sensor driver over `embedded-hal` (and `embedded-hal-async` under
//! `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Compensation uses Bosch's pure 32-bit integer formulas with zero floating-point codegen, zero
//! 64-bit or 128-bit arithmetic, and zero steady-state heap allocations. The driver implements
//! [`TempSensor`] / [`AsyncTempSensor`], [`HumiditySensor`] / [`AsyncHumiditySensor`], and
//! [`Barometer`] / [`AsyncBarometer`].
//!
//! Register addresses (`0x88..=0xA1`, `0xD0`, `0xE0`, `0xE1..=0xE7`, `0xF2..=0xF5`, `0xF7..=0xFE`),
//! chip ID (`0x60`), NVM trim layout, and 32-bit fixed-point compensation equations are taken from
//! the Bosch Sensortec BME280 Datasheet (BST-BME280-DS002, Rev. 1.23, Sections 4.2.2, 4.2.3 & 8.2)
//! and Linux v6.12 `drivers/iio/pressure/bmp280-core.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_barometer::AsyncBarometer;
pub use lemnos_contract_barometer::{BaroSample, Barometer};
#[cfg(feature = "async")]
pub use lemnos_contract_humidity::AsyncHumiditySensor;
pub use lemnos_contract_humidity::{HumiditySample, HumiditySensor};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address with `SDO` pulled low (default).
pub const ADDR_LOW: u8 = 0x76;
/// 7-bit I2C address with `SDO` pulled high.
pub const ADDR_HIGH: u8 = 0x77;
/// Default 7-bit I2C address (`ADDR_LOW` = `0x76`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;

/// Expected `CHIP_ID` (`0xD0`) for a Bosch BME280.
pub const CHIP_ID: u8 = 0x60;
/// Soft-reset command written to `RESET` (`0xE0`).
pub const SOFT_RESET_CMD: u8 = 0xB6;

/// Post-reset settle time in milliseconds (datasheet max startup time is 2 ms).
const SOFT_RESET_WAIT_MS: u32 = 3;
/// `STATUS` (`0xF3`) bit 3: conversion currently running.
const STATUS_MEASURING: u8 = 0x08;

/// Bosch BME280 8-bit register map (BST-BME280-DS002 Section 5.3).
pub mod reg {
    /// Start of the 26-byte temperature, pressure, and `dig_H1` NVM calibration block
    /// (`0x88..=0xA1`: `dig_T1..dig_T3`, `dig_P1..dig_P9`, reserved `0xA0`, `dig_H1` at `0xA1`).
    pub const CALIB_TP_START: u8 = 0x88;
    /// Chip identifier (`0x60` for BME280).
    pub const CHIP_ID: u8 = 0xD0;
    /// Soft-reset register (write `0xB6` to reset).
    pub const RESET: u8 = 0xE0;
    /// Start of the 7-byte humidity NVM calibration block (`0xE1..=0xE7`: `dig_H2..dig_H6`).
    pub const CALIB_H_START: u8 = 0xE1;
    /// Humidity oversampling (`osrs_h[2:0]`). Takes effect only after writing `CTRL_MEAS`.
    pub const CTRL_HUM: u8 = 0xF2;
    /// Measurement status (`measuring` bit 3, `im_update` bit 0).
    pub const STATUS: u8 = 0xF3;
    /// Temperature/pressure oversampling (`[7:5]`, `[4:2]`) and operating mode (`[1:0]`).
    pub const CTRL_MEAS: u8 = 0xF4;
    /// Standby duration (`[7:5]`), IIR filter coefficient (`[4:2]`), and 3-wire SPI enable (`[0]`).
    pub const CONFIG: u8 = 0xF5;
    /// Start of the 8-byte burst data block (`0xF7..=0xFE`: 20-bit pressure, 20-bit temperature,
    /// 16-bit humidity).
    pub const PRESS_MSB: u8 = 0xF7;
}

/// Oversampling setting shared by temperature, pressure, and humidity channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Oversampling {
    /// Measurement skipped (output remains at reset value).
    Skipped = 0,
    /// 1x oversampling.
    #[default]
    X1 = 1,
    /// 2x oversampling.
    X2 = 2,
    /// 4x oversampling.
    X4 = 3,
    /// 8x oversampling.
    X8 = 4,
    /// 16x oversampling.
    X16 = 5,
}

/// Sensor operating mode (`CTRL_MEAS` bits `[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SensorMode {
    /// Low-power sleep mode (no measurements).
    Sleep = 0,
    /// Single-shot forced measurement, then returns to sleep.
    Forced = 1,
    /// Periodic measurements separated by the configured standby time.
    #[default]
    Normal = 3,
}

/// Inactive standby duration in normal mode (`CONFIG` bits `[7:5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum StandbyTime {
    /// 0.5 ms standby.
    Ms0_5 = 0,
    /// 62.5 ms standby.
    Ms62_5 = 1,
    /// 125 ms standby.
    Ms125 = 2,
    /// 250 ms standby.
    Ms250 = 3,
    /// 500 ms standby.
    Ms500 = 4,
    /// 1000 ms standby.
    #[default]
    Ms1000 = 5,
    /// 10 ms standby.
    Ms10 = 6,
    /// 20 ms standby.
    Ms20 = 7,
}

/// IIR low-pass filter coefficient (`CONFIG` bits `[4:2]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum IirFilter {
    /// Filter disabled.
    #[default]
    Off = 0,
    /// Filter coefficient 2.
    X2 = 1,
    /// Filter coefficient 4.
    X4 = 2,
    /// Filter coefficient 8.
    X8 = 3,
    /// Filter coefficient 16.
    X16 = 4,
}

/// Initialization settings passed to [`Bme280::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SensorConfig {
    /// Temperature oversampling (`CTRL_MEAS[7:5]`).
    pub temp_os: Oversampling,
    /// Pressure oversampling (`CTRL_MEAS[4:2]`).
    pub press_os: Oversampling,
    /// Humidity oversampling (`CTRL_HUM[2:0]`).
    pub hum_os: Oversampling,
    /// Operating mode (`CTRL_MEAS[1:0]`).
    pub mode: SensorMode,
    /// Standby duration in normal mode (`CONFIG[7:5]`).
    pub standby: StandbyTime,
    /// IIR low-pass filter coefficient (`CONFIG[4:2]`).
    pub filter: IirFilter,
}

impl SensorConfig {
    /// Encodes the `CTRL_HUM` (`0xF2`) register byte.
    pub const fn ctrl_hum_byte(self) -> u8 {
        self.hum_os as u8
    }

    /// Encodes the `CONFIG` (`0xF5`) register byte (`spi3w_en = 0`).
    pub const fn config_byte(self) -> u8 {
        ((self.standby as u8) << 5) | ((self.filter as u8) << 2)
    }

    /// Encodes the `CTRL_MEAS` (`0xF4`) register byte.
    pub const fn ctrl_meas_byte(self) -> u8 {
        ((self.temp_os as u8) << 5) | ((self.press_os as u8) << 2) | (self.mode as u8)
    }
}

/// Uncompensated ADC readings decoded from the 8-byte burst at [`reg::PRESS_MSB`] (`0xF7..=0xFE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawData {
    /// 20-bit uncompensated pressure ADC count (`0..=0xF_FFFF`).
    pub press: i32,
    /// 20-bit uncompensated temperature ADC count (`0..=0xF_FFFF`).
    pub temp: i32,
    /// 16-bit uncompensated humidity ADC count (`0..=0xFFFF`).
    pub hum: i32,
}

impl RawData {
    /// Decodes the contiguous 8-byte readout from `0xF7..=0xFE`.
    pub const fn from_bytes(buf: [u8; 8]) -> Self {
        let press = ((buf[0] as i32) << 12) | ((buf[1] as i32) << 4) | ((buf[2] as i32) >> 4);
        let temp = ((buf[3] as i32) << 12) | ((buf[4] as i32) << 4) | ((buf[5] as i32) >> 4);
        let hum = ((buf[6] as i32) << 8) | (buf[7] as i32);
        Self { press, temp, hum }
    }
}

/// One coherent compensated temperature, pressure, and relative humidity sample in integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EnvSample {
    /// Compensated temperature in hundredths of a degree Celsius (`2508` = `+25.08 °C`).
    pub temp_c_x100: i16,
    /// Compensated barometric pressure in whole pascals (`101_325` = `1013.25 hPa`).
    pub pressure_pa: u32,
    /// Compensated relative humidity in hundredths of a percent (`0..=10_000`).
    pub rh_pct_x100: u16,
}

impl EnvSample {
    /// Projects this reading into a [`BaroSample`].
    pub const fn to_baro(self) -> BaroSample {
        BaroSample {
            pressure_pa: self.pressure_pa,
            temp_c_x100: self.temp_c_x100,
        }
    }

    /// Projects this reading into a [`HumiditySample`].
    pub const fn to_humidity(self) -> HumiditySample {
        HumiditySample {
            rh_pct_x100: self.rh_pct_x100,
            temp_c_x100: self.temp_c_x100,
        }
    }
}

/// Factory NVM trim coefficients from `0x88..=0xA1` and `0xE1..=0xE7` (BST-BME280-DS002
/// Section 4.2.2, Table 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Calibration {
    pub dig_t1: u16,
    pub dig_t2: i16,
    pub dig_t3: i16,
    pub dig_p1: u16,
    pub dig_p2: i16,
    pub dig_p3: i16,
    pub dig_p4: i16,
    pub dig_p5: i16,
    pub dig_p6: i16,
    pub dig_p7: i16,
    pub dig_p8: i16,
    pub dig_p9: i16,
    pub dig_h1: u8,
    pub dig_h2: i16,
    pub dig_h3: u8,
    pub dig_h4: i16,
    pub dig_h5: i16,
    pub dig_h6: i8,
}

impl Calibration {
    /// Parses the 26-byte block (`0x88..=0xA1`) and 7-byte humidity block (`0xE1..=0xE7`).
    ///
    /// Byte `0xA0` (`tp_block[24]`) is reserved. `dig_H4` (`0xE4`, `0xE5[3:0]`) and `dig_H5`
    /// (`0xE6`, `0xE5[7:4]`) are sign-extended from 12-bit two's complement into `i16`.
    pub const fn from_bytes(tp_block: [u8; 26], h_block: [u8; 7]) -> Self {
        let raw_h4 = ((h_block[3] as u16) << 4) | ((h_block[4] & 0x0F) as u16);
        let dig_h4 = ((raw_h4 << 4) as i16) >> 4;
        let raw_h5 = ((h_block[5] as u16) << 4) | ((h_block[4] >> 4) as u16);
        let dig_h5 = ((raw_h5 << 4) as i16) >> 4;

        Self {
            dig_t1: u16::from_le_bytes([tp_block[0], tp_block[1]]),
            dig_t2: i16::from_le_bytes([tp_block[2], tp_block[3]]),
            dig_t3: i16::from_le_bytes([tp_block[4], tp_block[5]]),
            dig_p1: u16::from_le_bytes([tp_block[6], tp_block[7]]),
            dig_p2: i16::from_le_bytes([tp_block[8], tp_block[9]]),
            dig_p3: i16::from_le_bytes([tp_block[10], tp_block[11]]),
            dig_p4: i16::from_le_bytes([tp_block[12], tp_block[13]]),
            dig_p5: i16::from_le_bytes([tp_block[14], tp_block[15]]),
            dig_p6: i16::from_le_bytes([tp_block[16], tp_block[17]]),
            dig_p7: i16::from_le_bytes([tp_block[18], tp_block[19]]),
            dig_p8: i16::from_le_bytes([tp_block[20], tp_block[21]]),
            dig_p9: i16::from_le_bytes([tp_block[22], tp_block[23]]),
            // tp_block[24] is reserved register 0xA0.
            dig_h1: tp_block[25],
            dig_h2: i16::from_le_bytes([h_block[0], h_block[1]]),
            dig_h3: h_block[2],
            dig_h4,
            dig_h5,
            dig_h6: h_block[6] as i8,
        }
    }

    /// Compensates a 20-bit raw temperature reading using pure 32-bit integer arithmetic
    /// (BST-BME280-DS002 Section 4.2.3 `BME280_compensate_T_int32`).
    ///
    /// Returns `(temp_c_x100, t_fine)`, where `temp_c_x100` is in hundredths of a degree Celsius
    /// (`2508` = `+25.08 °C`) and `t_fine` feeds pressure and humidity compensation.
    pub const fn compensate_temp_with_tfine(&self, adc_t: i32) -> (i16, i32) {
        let var1 = ((adc_t >> 3)
            .wrapping_sub((self.dig_t1 as i32) << 1)
            .wrapping_mul(self.dig_t2 as i32))
            >> 11;
        let diff = (adc_t >> 4).wrapping_sub(self.dig_t1 as i32);
        let var2 = ((diff.wrapping_mul(diff) >> 12).wrapping_mul(self.dig_t3 as i32)) >> 14;
        let t_fine = var1.wrapping_add(var2);
        let temp = t_fine.wrapping_mul(5).wrapping_add(128) >> 8;
        let clamped = if temp < i16::MIN as i32 {
            i16::MIN
        } else if temp > i16::MAX as i32 {
            i16::MAX
        } else {
            temp as i16
        };
        (clamped, t_fine)
    }

    /// Compensates a 20-bit raw pressure reading into whole pascals using pure 32-bit integer
    /// arithmetic (BST-BME280-DS002 Section 8.2 `BME280_compensate_P_int32`).
    ///
    /// Returns `0` when intermediate sensitivity `var1 <= 0` to prevent division by zero.
    pub const fn compensate_press_pa(&self, adc_p: i32, t_fine: i32) -> u32 {
        let var1 = (t_fine >> 1).wrapping_sub(64_000);
        let var1_shr2 = var1 >> 2;
        let var1_sq = var1_shr2.wrapping_mul(var1_shr2);
        let mut var2 = (var1_sq >> 11).wrapping_mul(self.dig_p6 as i32);
        var2 = var2.wrapping_add(var1.wrapping_mul(self.dig_p5 as i32).wrapping_shl(1));
        var2 = (var2 >> 2).wrapping_add((self.dig_p4 as i32).wrapping_shl(16));

        let var1_q18 = ((self.dig_p3 as i32).wrapping_mul(var1_sq >> 13) >> 3)
            .wrapping_add((self.dig_p2 as i32).wrapping_mul(var1) >> 1);
        // Algebraically equivalent to Bosch DS002 Section 8.2's
        // `((32768 + (var1_q18 >> 18)) * dig_p1) >> 15`, keeping 2 extra fractional bits
        // (`>> 16`, rounded) before multiplying by `dig_p1` so pure 32-bit math stays within
        // 2 Pa of the f64 reference without ever overflowing `i32`.
        let var1_q2 = var1_q18.wrapping_add(1 << 15) >> 16;
        let delta = var1_q2
            .wrapping_mul(self.dig_p1 as i32)
            .wrapping_add(1 << 16)
            >> 17;
        let var1 = (self.dig_p1 as i32).wrapping_add(delta);
        if var1 <= 0 {
            return 0;
        }

        let mut p =
            (1_048_576_i32.wrapping_sub(adc_p).wrapping_sub(var2 >> 12) as u32).wrapping_mul(3_125);
        let denom = var1 as u32;
        if p < 0x8000_0000 {
            p = (p << 1) / denom;
        } else {
            p = (p / denom).wrapping_mul(2);
        }

        let p_shr3 = (p >> 3) as i32;
        let corr1 = (self.dig_p9 as i32).wrapping_mul(p_shr3.wrapping_mul(p_shr3) >> 13) >> 12;
        let corr2 = ((p >> 2) as i32).wrapping_mul(self.dig_p8 as i32) >> 13;
        let adj = corr1.wrapping_add(corr2).wrapping_add(self.dig_p7 as i32) >> 4;
        let final_p = (p as i32).wrapping_add(adj);
        if final_p < 0 { 0 } else { final_p as u32 }
    }

    /// Compensates a 16-bit raw humidity reading into hundredths of a percent (`0..=10_000`)
    /// using pure 32-bit integer arithmetic (BST-BME280-DS002 Section 4.2.3
    /// `bme280_compensate_H_int32`).
    pub const fn compensate_hum_pct_x100(&self, adc_h: i32, t_fine: i32) -> u16 {
        let v = t_fine.wrapping_sub(76_800);
        let f1 = (adc_h
            .wrapping_shl(14)
            .wrapping_sub((self.dig_h4 as i32).wrapping_shl(20))
            .wrapping_sub((self.dig_h5 as i32).wrapping_mul(v))
            .wrapping_add(16_384))
            >> 15;

        let t1 = v.wrapping_mul(self.dig_h6 as i32) >> 10;
        let t2 = (v.wrapping_mul(self.dig_h3 as i32) >> 11).wrapping_add(32_768);
        let t3 = (t1.wrapping_mul(t2) >> 10).wrapping_add(2_097_152);
        let f2 = t3.wrapping_mul(self.dig_h2 as i32).wrapping_add(8_192) >> 14;

        let prod = f1.wrapping_mul(f2);
        let prod_shr15 = prod >> 15;
        let corr =
            ((prod_shr15.wrapping_mul(prod_shr15) >> 7).wrapping_mul(self.dig_h1 as i32)) >> 4;
        let v = prod.wrapping_sub(corr);

        let clamped = if v < 0 {
            0
        } else if v > 419_430_400 {
            419_430_400
        } else {
            v
        };
        let q22_10 = (clamped >> 12) as u32;
        let pct_x100 = ((q22_10 * 100) + 512) >> 10;
        if pct_x100 > 10_000 {
            10_000
        } else {
            pct_x100 as u16
        }
    }

    /// Compensates a complete [`RawData`] reading into an [`EnvSample`].
    pub const fn compensate_sample(&self, raw: RawData) -> EnvSample {
        let (temp_c_x100, t_fine) = self.compensate_temp_with_tfine(raw.temp);
        let pressure_pa = self.compensate_press_pa(raw.press, t_fine);
        let rh_pct_x100 = self.compensate_hum_pct_x100(raw.hum, t_fine);
        EnvSample {
            temp_c_x100,
            pressure_pa,
            rh_pct_x100,
        }
    }
}

/// Generic Bosch Sensortec BME280 environmental sensor driver over I2C.
#[derive(Debug)]
pub struct Bme280<I> {
    bus: I,
    address: u8,
    calib: Option<Calibration>,
    config: SensorConfig,
}

impl<I> Bme280<I> {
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
            calib: None,
            config: SensorConfig::default(),
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x76`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            calib: None,
            config: SensorConfig {
                temp_os: Oversampling::X1,
                press_os: Oversampling::X1,
                hum_os: Oversampling::X1,
                mode: SensorMode::Normal,
                standby: StandbyTime::Ms1000,
                filter: IirFilter::Off,
            },
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached NVM calibration parameters, if loaded via [`init`](Self::init) or
    /// [`read_calibration`](Self::read_calibration).
    pub const fn calibration(&self) -> Option<Calibration> {
        self.calib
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

impl<I: I2c> Bme280<I> {
    /// Reads the `CHIP_ID` (`0xD0`) register.
    pub fn chip_id(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_ID)
    }

    /// Non-destructively verifies that `CHIP_ID` matches [`CHIP_ID`] (`0x60`).
    ///
    /// Returns `NO_DEVICE` on mismatch without writing any register.
    pub fn probe(&mut self) -> Result<()> {
        if self.chip_id()? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Issues a software reset (`RESET = 0xB6`) and waits 3 ms (datasheet max startup is 2 ms).
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::RESET, SOFT_RESET_CMD)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Reads and caches the 26-byte (`0x88..=0xA1`) and 7-byte (`0xE1..=0xE7`) NVM trim blocks.
    pub fn read_calibration(&mut self) -> Result<Calibration> {
        let mut tp_block = [0u8; 26];
        let mut h_block = [0u8; 7];
        self.read_burst(reg::CALIB_TP_START, &mut tp_block)?;
        self.read_burst(reg::CALIB_H_START, &mut h_block)?;
        let calib = Calibration::from_bytes(tp_block, h_block);
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Probes the chip, runs [`soft_reset`](Self::soft_reset), loads NVM calibration, and writes
    /// `CTRL_HUM`, `CONFIG`, and `CTRL_MEAS` in that order.
    ///
    /// Writing `CTRL_HUM` before `CTRL_MEAS` is required by BST-BME280-DS002 Section 5.4.3 so
    /// humidity oversampling takes effect immediately, and writing `CONFIG` before `CTRL_MEAS`
    /// ensures it is written while the sensor is still in sleep mode.
    pub fn init<D: DelayNs>(&mut self, config: SensorConfig, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.read_calibration()?;
        self.config = config;

        self.write_reg(reg::CTRL_HUM, config.ctrl_hum_byte())?;
        self.write_reg(reg::CONFIG, config.config_byte())?;
        self.write_reg(reg::CTRL_MEAS, config.ctrl_meas_byte())?;
        Ok(())
    }

    /// Updates the operating mode in `CTRL_MEAS` (`0xF4`) while preserving oversampling settings.
    pub fn set_mode(&mut self, mode: SensorMode) -> Result<()> {
        let mut next = self.config;
        next.mode = mode;
        self.write_reg(reg::CTRL_MEAS, next.ctrl_meas_byte())?;
        self.config.mode = mode;
        Ok(())
    }

    /// Returns `true` while a conversion is active (`STATUS` bit 3 = `0x08`).
    pub fn is_measuring(&mut self) -> Result<bool> {
        Ok((self.read_reg(reg::STATUS)? & STATUS_MEASURING) != 0)
    }

    /// Reads the raw 8-byte burst from [`reg::PRESS_MSB`] (`0xF7..=0xFE`).
    pub fn read_raw(&mut self) -> Result<RawData> {
        let mut buf = [0u8; 8];
        self.read_burst(reg::PRESS_MSB, &mut buf)?;
        Ok(RawData::from_bytes(buf))
    }

    /// Reads and compensates temperature, pressure, and humidity from a single 8-byte burst.
    ///
    /// Returns `FAILED_PRECONDITION` if [`init`](Self::init) /
    /// [`read_calibration`](Self::read_calibration) has not been called yet.
    pub fn read_env_sample(&mut self) -> Result<EnvSample> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let raw = self.read_raw()?;
        Ok(calib.compensate_sample(raw))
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

impl<I: I2c> TempSensor for Bme280<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Ok(self.read_env_sample()?.temp_c_x100)
    }
}

impl<I: I2c> HumiditySensor for Bme280<I> {
    fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        Ok(self.read_env_sample()?.to_humidity())
    }
}

impl<I: I2c> Barometer for Bme280<I> {
    fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        Ok(self.read_env_sample()?.to_baro())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Bme280<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::CHIP_ID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.chip_id_async().await? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::RESET, SOFT_RESET_CMD).await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`read_calibration`](Self::read_calibration).
    pub async fn read_calibration_async(&mut self) -> Result<Calibration> {
        let mut tp_block = [0u8; 26];
        let mut h_block = [0u8; 7];
        self.read_burst_async(reg::CALIB_TP_START, &mut tp_block)
            .await?;
        self.read_burst_async(reg::CALIB_H_START, &mut h_block)
            .await?;
        let calib = Calibration::from_bytes(tp_block, h_block);
        self.calib = Some(calib);
        Ok(calib)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: SensorConfig,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.read_calibration_async().await?;
        self.config = config;

        self.write_reg_async(reg::CTRL_HUM, config.ctrl_hum_byte())
            .await?;
        self.write_reg_async(reg::CONFIG, config.config_byte())
            .await?;
        self.write_reg_async(reg::CTRL_MEAS, config.ctrl_meas_byte())
            .await?;
        Ok(())
    }

    /// Async twin of [`set_mode`](Self::set_mode).
    pub async fn set_mode_async(&mut self, mode: SensorMode) -> Result<()> {
        let mut next = self.config;
        next.mode = mode;
        self.write_reg_async(reg::CTRL_MEAS, next.ctrl_meas_byte())
            .await?;
        self.config.mode = mode;
        Ok(())
    }

    /// Async twin of [`is_measuring`](Self::is_measuring).
    pub async fn is_measuring_async(&mut self) -> Result<bool> {
        Ok((self.read_reg_async(reg::STATUS).await? & STATUS_MEASURING) != 0)
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<RawData> {
        let mut buf = [0u8; 8];
        self.read_burst_async(reg::PRESS_MSB, &mut buf).await?;
        Ok(RawData::from_bytes(buf))
    }

    /// Async twin of [`read_env_sample`](Self::read_env_sample).
    pub async fn read_env_sample_async(&mut self) -> Result<EnvSample> {
        let calib = self.calib.ok_or(Status::FAILED_PRECONDITION)?;
        let raw = self.read_raw_async().await?;
        Ok(calib.compensate_sample(raw))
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Bme280<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Ok(self.read_env_sample_async().await?.temp_c_x100)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncHumiditySensor for Bme280<I> {
    async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        Ok(self.read_env_sample_async().await?.to_humidity())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBarometer for Bme280<I> {
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        Ok(self.read_env_sample_async().await?.to_baro())
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent Bosch datasheet Section 8.1 f64 reference compensation for cross-checking.
    fn bosch_f64_reference(c: Calibration, raw: RawData) -> (f64, f64, f64) {
        let var1 = ((raw.temp as f64) / 16_384.0 - (c.dig_t1 as f64) / 1_024.0) * (c.dig_t2 as f64);
        let dt = (raw.temp as f64) / 131_072.0 - (c.dig_t1 as f64) / 8_192.0;
        let var2 = dt * dt * (c.dig_t3 as f64);
        let t_fine = var1 + var2;
        let temp_c = t_fine / 5_120.0;

        let mut p_var1 = t_fine / 2.0 - 64_000.0;
        let mut p_var2 = p_var1 * p_var1 * (c.dig_p6 as f64) / 32_768.0;
        p_var2 += p_var1 * (c.dig_p5 as f64) * 2.0;
        p_var2 = p_var2 / 4.0 + (c.dig_p4 as f64) * 65_536.0;
        p_var1 = ((c.dig_p3 as f64) * p_var1 * p_var1 / 524_288.0 + (c.dig_p2 as f64) * p_var1)
            / 524_288.0;
        p_var1 = (1.0 + p_var1 / 32_768.0) * (c.dig_p1 as f64);
        let press_pa = if p_var1 == 0.0 {
            0.0
        } else {
            let mut p = 1_048_576.0 - (raw.press as f64);
            p = (p - p_var2 / 4_096.0) * 6_250.0 / p_var1;
            let c1 = (c.dig_p9 as f64) * p * p / 2_147_483_648.0;
            let c2 = p * (c.dig_p8 as f64) / 32_768.0;
            p + (c1 + c2 + (c.dig_p7 as f64)) / 16.0
        };

        let mut var_h = t_fine - 76_800.0;
        var_h = ((raw.hum as f64)
            - ((c.dig_h4 as f64) * 64.0 + (c.dig_h5 as f64) / 16_384.0 * var_h))
            * ((c.dig_h2 as f64) / 65_536.0
                * (1.0
                    + (c.dig_h6 as f64) / 67_108_864.0
                        * var_h
                        * (1.0 + (c.dig_h3 as f64) / 67_108_864.0 * var_h)));
        var_h *= 1.0 - (c.dig_h1 as f64) * var_h / 524_288.0;
        let rh_pct = var_h.clamp(0.0, 100.0);

        (temp_c, press_pa, rh_pct)
    }

    fn datasheet_calib() -> Calibration {
        // Bosch BME280 datasheet Table 17 T/P reference trim + representative humidity trim.
        Calibration {
            dig_t1: 27_504,
            dig_t2: 26_435,
            dig_t3: -1_000,
            dig_p1: 36_477,
            dig_p2: -10_685,
            dig_p3: 3_024,
            dig_p4: 2_855,
            dig_p5: 140,
            dig_p6: -7,
            dig_p7: 15_500,
            dig_p8: -14_600,
            dig_p9: 6_000,
            dig_h1: 75,
            dig_h2: 370,
            dig_h3: 0,
            dig_h4: 334,
            dig_h5: 50,
            dig_h6: 30,
        }
    }

    #[test]
    fn pure_32bit_compensation_matches_bosch_f64_reference() {
        let calib = datasheet_calib();

        // Datasheet Section 4.2.3 reference point plus cold/hot, low/high pressure & humidity sweep.
        let points = [
            RawData {
                temp: 519_888,
                press: 415_148,
                hum: 29_500,
            },
            RawData {
                temp: 440_000,
                press: 480_000,
                hum: 23_000,
            },
            RawData {
                temp: 600_000,
                press: 350_000,
                hum: 35_000,
            },
            RawData {
                temp: 495_000,
                press: 390_000,
                hum: 20_000,
            },
            RawData {
                temp: 555_000,
                press: 450_000,
                hum: 40_000,
            },
        ];

        for raw in points {
            let sample = calib.compensate_sample(raw);
            let (ref_t, ref_p, ref_h) = bosch_f64_reference(calib, raw);

            let got_t = (sample.temp_c_x100 as f64) / 100.0;
            let got_p = sample.pressure_pa as f64;
            let got_h = (sample.rh_pct_x100 as f64) / 100.0;

            assert!(
                (got_t - ref_t).abs() <= 0.02,
                "temp mismatch: got {got_t} °C, ref {ref_t} °C for {raw:?}"
            );
            assert!(
                (got_p - ref_p).abs() <= 2.0,
                "press mismatch: got {got_p} Pa, ref {ref_p} Pa for {raw:?}"
            );
            assert!(
                (got_h - ref_h).abs() <= 0.05,
                "humidity mismatch: got {got_h} %RH, ref {ref_h} %RH for {raw:?}"
            );
        }

        // Exact Bosch datasheet worked example check: T = 25.08 °C, P = 100653 Pa.
        let (temp_c_x100, t_fine) = calib.compensate_temp_with_tfine(519_888);
        assert_eq!(temp_c_x100, 2508);
        assert_eq!(t_fine, 128_422);
        let press_pa = calib.compensate_press_pa(415_148, t_fine);
        assert!((press_pa as i32 - 100_653).abs() <= 2);
    }

    #[test]
    fn parses_calibration_including_negative_12bit_dig_h4_and_dig_h5() {
        let mut tp = [0u8; 26];
        tp[0..2].copy_from_slice(&27_504_u16.to_le_bytes());
        tp[2..4].copy_from_slice(&26_435_i16.to_le_bytes());
        tp[4..6].copy_from_slice(&(-1_000_i16).to_le_bytes());
        tp[6..8].copy_from_slice(&36_477_u16.to_le_bytes());
        tp[8..10].copy_from_slice(&(-10_685_i16).to_le_bytes());
        tp[10..12].copy_from_slice(&3_024_i16.to_le_bytes());
        tp[12..14].copy_from_slice(&2_855_i16.to_le_bytes());
        tp[14..16].copy_from_slice(&140_i16.to_le_bytes());
        tp[16..18].copy_from_slice(&(-7_i16).to_le_bytes());
        tp[18..20].copy_from_slice(&15_500_i16.to_le_bytes());
        tp[20..22].copy_from_slice(&(-14_600_i16).to_le_bytes());
        tp[22..24].copy_from_slice(&6_000_i16.to_le_bytes());
        tp[24] = 0xAA; // reserved 0xA0, ignored
        tp[25] = 75; // dig_h1

        // Encode dig_h4 = -300 (12-bit 0xED4: 0xE4 = 0xED, 0xE5[3:0] = 0x4)
        // and dig_h5 = -125 (12-bit 0xF83: 0xE6 = 0xF8, 0xE5[7:4] = 0x3).
        let h4_raw: u16 = (-300_i16 as u16) & 0x0FFF;
        let h5_raw: u16 = (-125_i16 as u16) & 0x0FFF;
        let mut hb = [0u8; 7];
        hb[0..2].copy_from_slice(&370_i16.to_le_bytes()); // dig_h2
        hb[2] = 0; // dig_h3
        hb[3] = (h4_raw >> 4) as u8; // 0xE4
        hb[4] = ((h4_raw & 0x0F) as u8) | (((h5_raw & 0x0F) as u8) << 4); // 0xE5
        hb[5] = (h5_raw >> 4) as u8; // 0xE6
        hb[6] = (-30_i8) as u8; // dig_h6

        let calib = Calibration::from_bytes(tp, hb);
        assert_eq!(calib.dig_t1, 27_504);
        assert_eq!(calib.dig_t3, -1_000);
        assert_eq!(calib.dig_p9, 6_000);
        assert_eq!(calib.dig_h1, 75);
        assert_eq!(calib.dig_h2, 370);
        assert_eq!(calib.dig_h3, 0);
        assert_eq!(calib.dig_h4, -300);
        assert_eq!(calib.dig_h5, -125);
        assert_eq!(calib.dig_h6, -30);

        // Also check 12-bit extremes: -2048 (0x800) and +2047 (0x7FF).
        let hb_ext = [0, 0, 0, 0x80, 0xF0, 0x7F, 0];
        let ext = Calibration::from_bytes(tp, hb_ext);
        assert_eq!(ext.dig_h4, -2048);
        assert_eq!(ext.dig_h5, 2047);

        // Cross-check negative dig_h4/dig_h5 humidity compensation against f64 reference.
        let raw = RawData {
            temp: 519_888,
            press: 415_148,
            hum: 12_000,
        };
        let sample = calib.compensate_sample(raw);
        let (_, _, ref_h) = bosch_f64_reference(calib, raw);
        let got_h = (sample.rh_pct_x100 as f64) / 100.0;
        assert!(
            (got_h - ref_h).abs() <= 0.05,
            "negative H4/H5 humidity mismatch: got {got_h}, ref {ref_h}"
        );
    }

    #[test]
    fn raw_data_decoding_and_zero_calib_safety() {
        let raw = RawData::from_bytes([0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0x73, 0x3C]);
        assert_eq!(raw.press, 415_148);
        assert_eq!(raw.temp, 519_888);
        assert_eq!(raw.hum, 29_500);

        // Zeroed calibration must never divide by zero or panic.
        let zero = Calibration::default();
        assert_eq!(zero.compensate_press_pa(415_148, 128_422), 0);
        let sample = zero.compensate_sample(raw);
        assert!(sample.rh_pct_x100 <= 10_000);
    }
}
