//! Generic, board-agnostic Sensirion SHT30 / SHT31 / SHT35 digital humidity and temperature
//! sensor driver over I2C (`0x44` / `0x45`, 16-bit big-endian command words).
//!
//! Status: `untested on board`.
//!
//! Every measurement and status read validates Sensirion's CRC-8 checksum (polynomial `0x31`,
//! init `0xFF`, returning `Status::IO` on mismatch) and converts raw 16-bit ADC counts to fixed-point
//! integer units (`rh_pct_x100: u16`, `temp_c_x100: i16`) with pure 32-bit integer arithmetic,
//! zero floats, zero 64-bit divisions, and zero steady-state allocations. Implements both
//! [`HumiditySensor`] / [`AsyncHumiditySensor`] and [`TempSensor`] / [`AsyncTempSensor`].
//!
//! Command opcodes, CRC-8 polynomial (`0x31`, init `0xFF`, test vector `[0xBE, 0xEF] -> 0x92`),
//! heater control (`0x306D` / `0x3066`), status register (`0xF32D` / `0x3041`), measurement times,
//! and conversion formulas (`T = -45 + 175 * S_T / 65535`, `RH = 100 * S_RH / 65535`) follow the
//! Sensirion SHT3x-DIS Datasheet (Version 5).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_humidity::AsyncHumiditySensor;
pub use lemnos_contract_humidity::{HumiditySample, HumiditySensor};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// 7-bit I2C address with `ADDR` pin tied low (default).
pub const ADDR_LOW: u8 = 0x44;
/// 7-bit I2C address with `ADDR` pin tied high.
pub const ADDR_HIGH: u8 = 0x45;
/// Default 7-bit I2C address (`ADDR_LOW` = `0x44`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;

/// Soft-reset settle delay in milliseconds (datasheet: max 1.5 ms).
const SOFT_RESET_WAIT_MS: u32 = 2;

/// Sensirion SHT3x 16-bit big-endian command codes (SHT3x-DIS Datasheet Tables 8–16).
pub mod cmd {
    /// Single-shot, no clock stretching, high repeatability (15 ms).
    pub const SINGLE_NO_STRETCH_HIGH: u16 = 0x2400;
    /// Single-shot, no clock stretching, medium repeatability (6 ms).
    pub const SINGLE_NO_STRETCH_MED: u16 = 0x240B;
    /// Single-shot, no clock stretching, low repeatability (4 ms).
    pub const SINGLE_NO_STRETCH_LOW: u16 = 0x2416;
    /// Single-shot, clock stretching enabled, high repeatability.
    pub const SINGLE_STRETCH_HIGH: u16 = 0x2C06;
    /// Single-shot, clock stretching enabled, medium repeatability.
    pub const SINGLE_STRETCH_MED: u16 = 0x2C0D;
    /// Single-shot, clock stretching enabled, low repeatability.
    pub const SINGLE_STRETCH_LOW: u16 = 0x2C10;
    /// Fetch latest data in periodic measurement mode.
    pub const FETCH_DATA: u16 = 0xE000;
    /// Break (stop periodic measurement mode).
    pub const BREAK: u16 = 0x3093;
    /// Soft reset (reloads calibration memory, 1.5 ms max).
    pub const SOFT_RESET: u16 = 0x30A2;
    /// Enable internal heater (plausibility check / condensation removal).
    pub const HEATER_ENABLE: u16 = 0x306D;
    /// Disable internal heater.
    pub const HEATER_DISABLE: u16 = 0x3066;
    /// Read 16-bit status register + CRC-8.
    pub const READ_STATUS: u16 = 0xF32D;
    /// Clear sticky status register flags.
    pub const CLEAR_STATUS: u16 = 0x3041;
}

/// Measurement repeatability (trades noise floor for conversion time and energy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Repeatability {
    /// Low repeatability (~4 ms max conversion time).
    Low,
    /// Medium repeatability (~6 ms max conversion time).
    Medium,
    /// High repeatability (~15 ms max conversion time).
    #[default]
    High,
}

impl Repeatability {
    /// Worst-case conversion time in milliseconds (SHT3x datasheet Table 4).
    pub const fn measurement_ms(self) -> u32 {
        match self {
            Self::Low => 4,
            Self::Medium => 6,
            Self::High => 15,
        }
    }

    const fn single_no_stretch_cmd(self) -> u16 {
        match self {
            Self::Low => cmd::SINGLE_NO_STRETCH_LOW,
            Self::Medium => cmd::SINGLE_NO_STRETCH_MED,
            Self::High => cmd::SINGLE_NO_STRETCH_HIGH,
        }
    }

    const fn single_stretch_cmd(self) -> u16 {
        match self {
            Self::Low => cmd::SINGLE_STRETCH_LOW,
            Self::Medium => cmd::SINGLE_STRETCH_MED,
            Self::High => cmd::SINGLE_STRETCH_HIGH,
        }
    }
}

/// Periodic measurement sampling rate (measurements per second).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PeriodicRate {
    /// 0.5 measurements per second.
    Mps0_5,
    /// 1 measurement per second.
    #[default]
    Mps1,
    /// 2 measurements per second.
    Mps2,
    /// 4 measurements per second.
    Mps4,
    /// 10 measurements per second.
    Mps10,
}

impl PeriodicRate {
    const fn start_cmd(self, rep: Repeatability) -> u16 {
        match (self, rep) {
            (Self::Mps0_5, Repeatability::High) => 0x2032,
            (Self::Mps0_5, Repeatability::Medium) => 0x2024,
            (Self::Mps0_5, Repeatability::Low) => 0x202F,
            (Self::Mps1, Repeatability::High) => 0x2130,
            (Self::Mps1, Repeatability::Medium) => 0x2126,
            (Self::Mps1, Repeatability::Low) => 0x212D,
            (Self::Mps2, Repeatability::High) => 0x2236,
            (Self::Mps2, Repeatability::Medium) => 0x2220,
            (Self::Mps2, Repeatability::Low) => 0x222B,
            (Self::Mps4, Repeatability::High) => 0x2334,
            (Self::Mps4, Repeatability::Medium) => 0x2322,
            (Self::Mps4, Repeatability::Low) => 0x2329,
            (Self::Mps10, Repeatability::High) => 0x2737,
            (Self::Mps10, Repeatability::Medium) => 0x2721,
            (Self::Mps10, Repeatability::Low) => 0x272A,
        }
    }
}

/// Decoded 16-bit SHT3x status register (`0xF32D`, datasheet Table 17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatusRegister(pub u16);

impl StatusRegister {
    /// Bit 0: checksum of last write transfer failed.
    pub const fn write_crc_error(self) -> bool {
        (self.0 & (1 << 0)) != 0
    }

    /// Bit 1: last command was not executed.
    pub const fn command_failed(self) -> bool {
        (self.0 & (1 << 1)) != 0
    }

    /// Bit 4: system reset detected since last `clear_status()`.
    pub const fn reset_detected(self) -> bool {
        (self.0 & (1 << 4)) != 0
    }

    /// Bit 10: temperature tracking alert.
    pub const fn temp_alert(self) -> bool {
        (self.0 & (1 << 10)) != 0
    }

    /// Bit 11: relative humidity tracking alert.
    pub const fn rh_alert(self) -> bool {
        (self.0 & (1 << 11)) != 0
    }

    /// Bit 13: internal heater is currently on.
    pub const fn heater_on(self) -> bool {
        (self.0 & (1 << 13)) != 0
    }

    /// Bit 15: at least one pending alert exists.
    pub const fn alert_pending(self) -> bool {
        (self.0 & (1 << 15)) != 0
    }
}

/// Computes Sensirion CRC-8 (polynomial `0x31`, initial value `0xFF`, final XOR `0x00`).
pub const fn crc8(data: &[u8]) -> u8 {
    let mut crc: u8 = 0xFF;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i];
        let mut bit = 0;
        while bit < 8 {
            if (crc & 0x80) != 0 {
                crc = (crc << 1) ^ 0x31;
            } else {
                crc <<= 1;
            }
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// Converts a raw 16-bit SHT3x temperature word to hundredths of a degree Celsius (`°C * 100`,
/// `-45.00..=+130.00 °C`) using pure 32-bit integer arithmetic.
pub const fn raw_temp_to_c_x100(raw: u16) -> i16 {
    let scaled = ((raw as u32) * 17_500 + 32_767) / 65_535;
    (scaled as i32 - 4_500) as i16
}

/// Converts a raw 16-bit SHT3x humidity word to hundredths of a percent (`0..=10_000`)
/// using pure 32-bit integer arithmetic.
pub const fn raw_rh_to_pct_x100(raw: u16) -> u16 {
    (((raw as u32) * 10_000 + 32_767) / 65_535) as u16
}

/// Validates both Sensirion CRC-8 bytes and decodes a 6-byte measurement burst
/// `[T_MSB, T_LSB, T_CRC, RH_MSB, RH_LSB, RH_CRC]` into a [`HumiditySample`].
pub const fn decode_measurement(buf: [u8; 6]) -> Result<HumiditySample> {
    if crc8(&[buf[0], buf[1]]) != buf[2] || crc8(&[buf[3], buf[4]]) != buf[5] {
        return Err(Status::IO);
    }
    let raw_t = u16::from_be_bytes([buf[0], buf[1]]);
    let raw_rh = u16::from_be_bytes([buf[3], buf[4]]);
    Ok(HumiditySample {
        rh_pct_x100: raw_rh_to_pct_x100(raw_rh),
        temp_c_x100: raw_temp_to_c_x100(raw_t),
    })
}

/// Generic Sensirion SHT30 / SHT31 / SHT35 I2C humidity & temperature sensor driver.
#[derive(Debug)]
pub struct Sht3x<I> {
    bus: I,
    address: u8,
    repeatability: Repeatability,
    periodic: bool,
}

impl<I> Sht3x<I> {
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
            repeatability: Repeatability::High,
            periodic: false,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x44`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            repeatability: Repeatability::High,
            periodic: false,
        }
    }

    /// Sets the repeatability used by single-shot reads and [`HumiditySensor::read_humidity_fixed`].
    pub const fn with_repeatability(mut self, repeatability: Repeatability) -> Self {
        self.repeatability = repeatability;
        self
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active repeatability setting.
    pub const fn repeatability(&self) -> Repeatability {
        self.repeatability
    }

    /// Returns whether periodic measurement mode is currently active.
    pub const fn is_periodic(&self) -> bool {
        self.periodic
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

impl<I: I2c> Sht3x<I> {
    /// Reads and CRC-validates the 16-bit status register (`0xF32D`).
    pub fn read_status(&mut self) -> Result<StatusRegister> {
        let mut buf = [0u8; 3];
        self.bus
            .write_read(self.address, &cmd::READ_STATUS.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        if crc8(&[buf[0], buf[1]]) != buf[2] {
            return Err(Status::IO);
        }
        Ok(StatusRegister(u16::from_be_bytes([buf[0], buf[1]])))
    }

    /// Clears sticky flags in the status register (`0x3041`).
    pub fn clear_status(&mut self) -> Result<()> {
        self.write_cmd(cmd::CLEAR_STATUS)
    }

    /// Issues a software reset (`0x30A2`) and waits 2 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_cmd(cmd::SOFT_RESET)?;
        self.periodic = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Enables (`true`, `0x306D`) or disables (`false`, `0x3066`) the internal heater.
    pub fn set_heater(&mut self, on: bool) -> Result<()> {
        let opcode = if on {
            cmd::HEATER_ENABLE
        } else {
            cmd::HEATER_DISABLE
        };
        self.write_cmd(opcode)
    }

    /// Starts periodic measurements at `rate` and `repeatability`. Subsequent
    /// [`fetch_periodic`](Self::fetch_periodic) or [`HumiditySensor::read_humidity_fixed`] calls
    /// fetch the latest reading without software delay.
    pub fn start_periodic(
        &mut self,
        rate: PeriodicRate,
        repeatability: Repeatability,
    ) -> Result<()> {
        self.write_cmd(rate.start_cmd(repeatability))?;
        self.repeatability = repeatability;
        self.periodic = true;
        Ok(())
    }

    /// Stops periodic measurement mode (`BREAK`, `0x3093`).
    pub fn stop_periodic(&mut self) -> Result<()> {
        self.write_cmd(cmd::BREAK)?;
        self.periodic = false;
        Ok(())
    }

    /// Fetches the latest 6-byte measurement in periodic mode (`0xE000`) and verifies both CRCs.
    pub fn fetch_periodic(&mut self) -> Result<HumiditySample> {
        let mut buf = [0u8; 6];
        self.bus
            .write_read(self.address, &cmd::FETCH_DATA.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        decode_measurement(buf)
    }

    /// Runs a non-clock-stretching single-shot measurement using `delay`, then reads and
    /// CRC-validates the 6-byte response.
    pub fn measure_single_shot<D: DelayNs>(
        &mut self,
        repeatability: Repeatability,
        delay: &mut D,
    ) -> Result<HumiditySample> {
        self.write_cmd(repeatability.single_no_stretch_cmd())?;
        delay.delay_ms(repeatability.measurement_ms());
        let mut buf = [0u8; 6];
        self.bus.read(self.address, &mut buf).map_err(i2c_status)?;
        decode_measurement(buf)
    }

    /// Reads one humidity + temperature sample without a delay object: uses `FETCH_DATA` when
    /// periodic mode is active, or a clock-stretched single-shot command otherwise.
    pub fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        if self.periodic {
            return self.fetch_periodic();
        }
        let mut buf = [0u8; 6];
        self.bus
            .write_read(
                self.address,
                &self.repeatability.single_stretch_cmd().to_be_bytes(),
                &mut buf,
            )
            .map_err(i2c_status)?;
        decode_measurement(buf)
    }

    fn write_cmd(&mut self, command: u16) -> Result<()> {
        self.bus
            .write(self.address, &command.to_be_bytes())
            .map_err(i2c_status)
    }
}

impl<I: I2c> HumiditySensor for Sht3x<I> {
    fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        Sht3x::read_humidity_fixed(self)
    }
}

impl<I: I2c> TempSensor for Sht3x<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        self.read_humidity_fixed().map(|s| s.temp_c_x100)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Sht3x<I> {
    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusRegister> {
        let mut buf = [0u8; 3];
        self.bus
            .write_read(self.address, &cmd::READ_STATUS.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        if crc8(&[buf[0], buf[1]]) != buf[2] {
            return Err(Status::IO);
        }
        Ok(StatusRegister(u16::from_be_bytes([buf[0], buf[1]])))
    }

    /// Async twin of [`clear_status`](Self::clear_status).
    pub async fn clear_status_async(&mut self) -> Result<()> {
        self.write_cmd_async(cmd::CLEAR_STATUS).await
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_cmd_async(cmd::SOFT_RESET).await?;
        self.periodic = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`set_heater`](Self::set_heater).
    pub async fn set_heater_async(&mut self, on: bool) -> Result<()> {
        let opcode = if on {
            cmd::HEATER_ENABLE
        } else {
            cmd::HEATER_DISABLE
        };
        self.write_cmd_async(opcode).await
    }

    /// Async twin of [`start_periodic`](Self::start_periodic).
    pub async fn start_periodic_async(
        &mut self,
        rate: PeriodicRate,
        repeatability: Repeatability,
    ) -> Result<()> {
        self.write_cmd_async(rate.start_cmd(repeatability)).await?;
        self.repeatability = repeatability;
        self.periodic = true;
        Ok(())
    }

    /// Async twin of [`stop_periodic`](Self::stop_periodic).
    pub async fn stop_periodic_async(&mut self) -> Result<()> {
        self.write_cmd_async(cmd::BREAK).await?;
        self.periodic = false;
        Ok(())
    }

    /// Async twin of [`fetch_periodic`](Self::fetch_periodic).
    pub async fn fetch_periodic_async(&mut self) -> Result<HumiditySample> {
        let mut buf = [0u8; 6];
        self.bus
            .write_read(self.address, &cmd::FETCH_DATA.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        decode_measurement(buf)
    }

    /// Async twin of [`measure_single_shot`](Self::measure_single_shot).
    pub async fn measure_single_shot_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        repeatability: Repeatability,
        delay: &mut D,
    ) -> Result<HumiditySample> {
        self.write_cmd_async(repeatability.single_no_stretch_cmd())
            .await?;
        delay.delay_ms(repeatability.measurement_ms()).await;
        let mut buf = [0u8; 6];
        self.bus
            .read(self.address, &mut buf)
            .await
            .map_err(i2c_status)?;
        decode_measurement(buf)
    }

    /// Async twin of [`read_humidity_fixed`](Self::read_humidity_fixed).
    pub async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        if self.periodic {
            return self.fetch_periodic_async().await;
        }
        let mut buf = [0u8; 6];
        self.bus
            .write_read(
                self.address,
                &self.repeatability.single_stretch_cmd().to_be_bytes(),
                &mut buf,
            )
            .await
            .map_err(i2c_status)?;
        decode_measurement(buf)
    }

    async fn write_cmd_async(&mut self, command: u16) -> Result<()> {
        self.bus
            .write(self.address, &command.to_be_bytes())
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncHumiditySensor for Sht3x<I> {
    async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        Sht3x::read_humidity_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Sht3x<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        self.read_humidity_fixed_async()
            .await
            .map(|s| s.temp_c_x100)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc8_matches_sensirion_datasheet_vector() {
        // SHT3x-DIS Datasheet Section 4.12 example: CRC([0xBE, 0xEF]) == 0x92.
        assert_eq!(crc8(&[0xBE, 0xEF]), 0x92);
    }

    #[test]
    fn raw_conversions_and_crc_validation_work_without_floats() {
        assert_eq!(raw_temp_to_c_x100(0), -4_500);
        assert_eq!(raw_temp_to_c_x100(26_214), 2_500);
        assert_eq!(raw_temp_to_c_x100(u16::MAX), 13_000);

        assert_eq!(raw_rh_to_pct_x100(0), 0);
        assert_eq!(raw_rh_to_pct_x100(32_768), 5_000);
        assert_eq!(raw_rh_to_pct_x100(u16::MAX), 10_000);

        let t = 26_214u16.to_be_bytes();
        let rh = 32_768u16.to_be_bytes();
        let good = [t[0], t[1], crc8(&t), rh[0], rh[1], crc8(&rh)];
        assert_eq!(
            decode_measurement(good),
            Ok(HumiditySample {
                rh_pct_x100: 5_000,
                temp_c_x100: 2_500,
            })
        );

        let mut bad_t = good;
        bad_t[2] ^= 0x01;
        assert_eq!(decode_measurement(bad_t), Err(Status::IO));

        let mut bad_rh = good;
        bad_rh[5] ^= 0x80;
        assert_eq!(decode_measurement(bad_rh), Err(Status::IO));
    }
}
