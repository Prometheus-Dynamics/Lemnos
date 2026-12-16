//! Generic, board-agnostic Vishay VEML7700 high-accuracy I2C ambient light sensor driver
//! (`0x10`, 16-bit little-endian command registers).
//!
//! Status: `untested on board`.
//!
//! Converts raw 16-bit ALS counts into integer millilux (`mlux`, `0.001 lux` units) across all
//! 24 gain / integration-time combinations (`3.6 mlux/cnt` at `x2 / 800 ms` up to
//! `1843.2 mlux/cnt` at `x1/8 / 25 ms`) using pure 32-bit integer arithmetic (`18 / 5 mlux` base
//! step), with zero floating-point codegen, zero 64-bit divisions, and zero steady-state
//! allocations. Implements [`AmbientLight`] and [`AsyncAmbientLight`].
//!
//! Command codes (`0x00..=0x07`), `ALS_CONF_0` bitfields, power-saving modes, interrupt status
//! bits, and the exact linear resolution table (`0.0036..1.8432 lux/cnt`) follow the Vishay
//! VEML7700 Datasheet (Rev. 1.7, Doc. 84286), Vishay Application Note "Designing the VEML7700 Into
//! an Application" (Rev. 1.2, Doc. 84323), and Linux v6.12 `drivers/iio/light/veml6030.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_ambient_light::AsyncAmbientLight;
pub use lemnos_contract_ambient_light::{AmbientLight, LightSample};
pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C slave address of the VEML7700.
pub const DEFAULT_ADDRESS: u8 = 0x10;

/// VEML7700 8-bit command codes (16-bit little-endian data words on the I2C wire).
pub mod reg {
    /// ALS configuration register (gain, integration time, persistence, interrupt enable, shutdown).
    pub const ALS_CONF_0: u8 = 0x00;
    /// High threshold window setting (16-bit LE).
    pub const ALS_WH: u8 = 0x01;
    /// Low threshold window setting (16-bit LE).
    pub const ALS_WL: u8 = 0x02;
    /// Power saving mode register (`PSM[2:1]`, `PSM_EN[0]`).
    pub const POWER_SAVING: u8 = 0x03;
    /// 16-bit high-resolution ALS output data (read-only, LE).
    pub const ALS: u8 = 0x04;
    /// 16-bit broadband WHITE channel output data (read-only, LE).
    pub const WHITE: u8 = 0x05;
    /// Interrupt status register (bit 15 = low threshold, bit 14 = high threshold; clears on read).
    pub const ALS_INT: u8 = 0x06;
    /// Optional device ID register on newer silicon revisions (read-only).
    pub const ID: u8 = 0x07;

    /// `ALS_CONF_0` bit 0: `1` = shut down, `0` = power on.
    pub const CONF_SD: u16 = 1 << 0;
    /// `ALS_CONF_0` bit 1: `1` = enable threshold interrupt.
    pub const CONF_INT_EN: u16 = 1 << 1;
    /// `ALS_INT` bit 14: high threshold exceeded.
    pub const INT_TH_HIGH: u16 = 1 << 14;
    /// `ALS_INT` bit 15: low threshold crossed.
    pub const INT_TH_LOW: u16 = 1 << 15;
}

/// ALS gain selection (`ALS_CONF_0[12:11]`, Vishay Doc. 84286 Table 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Gain {
    /// Gain x1 (`0b00`).
    #[default]
    X1 = 0b00,
    /// Gain x2 (`0b01`, highest sensitivity).
    X2 = 0b01,
    /// Gain x1/8 (`0b10`, widest dynamic range up to ~120 klux).
    X1_8 = 0b10,
    /// Gain x1/4 (`0b11`).
    X1_4 = 0b11,
}

impl Gain {
    /// Resolution multiplier relative to `Gain::X2` (`1`, `2`, `8`, `16`).
    pub const fn scale_factor(self) -> u16 {
        match self {
            Self::X2 => 1,
            Self::X1 => 2,
            Self::X1_4 => 8,
            Self::X1_8 => 16,
        }
    }
}

/// ALS integration time (`ALS_CONF_0[9:6]`, Vishay Doc. 84286 Table 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum IntegrationTime {
    /// 25 ms (`0b1100`).
    It25ms = 0b1100,
    /// 50 ms (`0b1000`).
    It50ms = 0b1000,
    /// 100 ms (`0b0000`, default).
    #[default]
    It100ms = 0b0000,
    /// 200 ms (`0b0001`).
    It200ms = 0b0001,
    /// 400 ms (`0b0010`).
    It400ms = 0b0010,
    /// 800 ms (`0b0011`, highest resolution).
    It800ms = 0b0011,
}

impl IntegrationTime {
    /// Integration time in milliseconds.
    pub const fn as_ms(self) -> u16 {
        match self {
            Self::It25ms => 25,
            Self::It50ms => 50,
            Self::It100ms => 100,
            Self::It200ms => 200,
            Self::It400ms => 400,
            Self::It800ms => 800,
        }
    }

    /// Resolution multiplier relative to `IntegrationTime::It800ms` (`1..=32`).
    pub const fn scale_factor(self) -> u16 {
        match self {
            Self::It800ms => 1,
            Self::It400ms => 2,
            Self::It200ms => 4,
            Self::It100ms => 8,
            Self::It50ms => 16,
            Self::It25ms => 32,
        }
    }
}

/// Interrupt persistence protect count (`ALS_CONF_0[5:4]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Persistence {
    /// 1 consecutive out-of-window sample triggers interrupt.
    #[default]
    One = 0b00,
    /// 2 consecutive samples.
    Two = 0b01,
    /// 4 consecutive samples.
    Four = 0b10,
    /// 8 consecutive samples.
    Eight = 0b11,
}

/// Power-saving mode selection (`POWER_SAVING` reg `0x03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PowerSaving {
    /// Power-saving disabled (continuous conversions).
    #[default]
    Disabled,
    /// Mode 1 (500 ms wait between measurements).
    Mode1,
    /// Mode 2 (1000 ms wait).
    Mode2,
    /// Mode 3 (2000 ms wait).
    Mode3,
    /// Mode 4 (4000 ms wait).
    Mode4,
}

impl PowerSaving {
    /// Encodes the 16-bit `POWER_SAVING` register value (`0x03`).
    pub const fn encode(self) -> u16 {
        match self {
            Self::Disabled => 0x0000,
            Self::Mode1 => 0x0001,
            Self::Mode2 => 0x0003,
            Self::Mode3 => 0x0005,
            Self::Mode4 => 0x0007,
        }
    }
}

/// Configuration for [`Veml7700::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// Photodiode gain (`X1`, `X2`, `X1_4`, `X1_8`).
    pub gain: Gain,
    /// Conversion integration time (`25..=800 ms`).
    pub integration_time: IntegrationTime,
    /// Interrupt persistence protect count.
    pub persistence: Persistence,
    /// Enable threshold interrupt (`ALS_INT_EN`).
    pub interrupt_enable: bool,
    /// Start powered down (`true`) or actively measuring (`false`, default).
    pub shutdown: bool,
    /// Power-saving mode (`0x03`).
    pub power_saving: PowerSaving,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            gain: Gain::X1,
            integration_time: IntegrationTime::It100ms,
            persistence: Persistence::One,
            interrupt_enable: false,
            shutdown: false,
            power_saving: PowerSaving::Disabled,
        }
    }
}

impl SensorConfig {
    /// Encodes the 16-bit `ALS_CONF_0` register word (`0x00`).
    pub const fn encode_conf0(self) -> u16 {
        let gain = (self.gain as u16) << 11;
        let it = (self.integration_time as u16) << 6;
        let pers = (self.persistence as u16) << 4;
        let int_en = if self.interrupt_enable {
            reg::CONF_INT_EN
        } else {
            0
        };
        let sd = if self.shutdown { reg::CONF_SD } else { 0 };
        gain | it | pers | int_en | sd
    }
}

/// Decoded interrupt flags from `ALS_INT` (`0x06`, cleared on read).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InterruptStatus {
    /// Raw 16-bit register word.
    pub raw: u16,
}

impl InterruptStatus {
    /// High threshold (`ALS_WH`) was exceeded.
    pub const fn high_threshold(self) -> bool {
        (self.raw & reg::INT_TH_HIGH) != 0
    }

    /// Low threshold (`ALS_WL`) was crossed.
    pub const fn low_threshold(self) -> bool {
        (self.raw & reg::INT_TH_LOW) != 0
    }
}

/// Returns the sensor's exact linear resolution in tenths of a millilux per count
/// (`36` = `3.6 mlux/cnt` at `Gain::X2` / `It800ms`, `18_432` = `1843.2 mlux/cnt` at `Gain::X1_8`
/// / `It25ms`).
pub const fn resolution_mlux_x10(gain: Gain, it: IntegrationTime) -> u32 {
    36u32 * (gain.scale_factor() as u32) * (it.scale_factor() as u32)
}

/// Converts a raw 16-bit VEML7700 ALS count into linear illuminance in millilux (`mlux`) using
/// pure 32-bit integer arithmetic (`round(raw * scale * 18 / 5)`).
///
/// Maximum intermediate product is `65_535 * 512 * 18 = 603_970_560 < u32::MAX`, emitting zero
/// floating-point or 64-bit division instructions.
pub const fn raw_to_millilux(raw: u16, gain: Gain, it: IntegrationTime) -> u32 {
    let scale = (gain.scale_factor() as u32) * (it.scale_factor() as u32);
    let numer = (raw as u32) * scale * 18;
    (numer + 2) / 5
}

/// Generic Vishay VEML7700 I2C ambient light sensor driver.
#[derive(Debug)]
pub struct Veml7700<I> {
    bus: I,
    address: u8,
    config: SensorConfig,
}

impl<I> Veml7700<I> {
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
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x10`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            config: SensorConfig {
                gain: Gain::X1,
                integration_time: IntegrationTime::It100ms,
                persistence: Persistence::One,
                interrupt_enable: false,
                shutdown: false,
                power_saving: PowerSaving::Disabled,
            },
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the active cached [`SensorConfig`].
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
}

impl<I: I2c> Veml7700<I> {
    /// Applies `config` (`ALS_CONF_0` and `POWER_SAVING`) and caches it.
    pub fn init(&mut self, config: SensorConfig) -> Result<()> {
        self.write_u16(reg::ALS_CONF_0, config.encode_conf0())?;
        self.write_u16(reg::POWER_SAVING, config.power_saving.encode())?;
        self.config = config;
        Ok(())
    }

    /// Enters (`true`) or exits (`false`) software shutdown (`ALS_CONF_0.SD`).
    pub fn set_shutdown(&mut self, shutdown: bool) -> Result<()> {
        let mut next = self.config;
        next.shutdown = shutdown;
        self.write_u16(reg::ALS_CONF_0, next.encode_conf0())?;
        self.config = next;
        Ok(())
    }

    /// Updates gain and integration time in `ALS_CONF_0`.
    pub fn set_gain_and_integration(
        &mut self,
        gain: Gain,
        integration_time: IntegrationTime,
    ) -> Result<()> {
        let mut next = self.config;
        next.gain = gain;
        next.integration_time = integration_time;
        self.write_u16(reg::ALS_CONF_0, next.encode_conf0())?;
        self.config = next;
        Ok(())
    }

    /// Updates power-saving mode (`POWER_SAVING`, `0x03`).
    pub fn set_power_saving(&mut self, power_saving: PowerSaving) -> Result<()> {
        self.write_u16(reg::POWER_SAVING, power_saving.encode())?;
        self.config.power_saving = power_saving;
        Ok(())
    }

    /// Programs the raw 16-bit low and high interrupt window thresholds (`ALS_WL`, `ALS_WH`).
    ///
    /// Returns `INVALID_ARGUMENT` if `low > high`.
    pub fn set_thresholds(&mut self, low: u16, high: u16) -> Result<()> {
        if low > high {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16(reg::ALS_WL, low)?;
        self.write_u16(reg::ALS_WH, high)
    }

    /// Reads the raw 16-bit ALS count (`ALS`, `0x04`).
    pub fn read_als_raw(&mut self) -> Result<u16> {
        self.read_u16(reg::ALS)
    }

    /// Reads the raw 16-bit broadband WHITE channel count (`WHITE`, `0x05`).
    pub fn read_white_raw(&mut self) -> Result<u16> {
        self.read_u16(reg::WHITE)
    }

    /// Reads and clears the threshold interrupt flags (`ALS_INT`, `0x06`).
    pub fn read_interrupt_status(&mut self) -> Result<InterruptStatus> {
        Ok(InterruptStatus {
            raw: self.read_u16(reg::ALS_INT)?,
        })
    }

    /// Reads the optional device ID register (`ID`, `0x07`).
    pub fn read_device_id(&mut self) -> Result<u16> {
        self.read_u16(reg::ID)
    }

    /// Reads both `ALS` and `WHITE` channels and converts `ALS` to integer millilux.
    pub fn read_light_fixed(&mut self) -> Result<LightSample> {
        let als = self.read_als_raw()?;
        let white = self.read_white_raw()?;
        Ok(LightSample {
            millilux: raw_to_millilux(als, self.config.gain, self.config.integration_time),
            white_raw: Some(white),
        })
    }

    fn read_u16(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf))
    }

    fn write_u16(&mut self, register: u8, value: u16) -> Result<()> {
        let v = value.to_le_bytes();
        self.bus
            .write(self.address, &[register, v[0], v[1]])
            .map_err(i2c_status)
    }
}

impl<I: I2c> AmbientLight for Veml7700<I> {
    fn read_light_fixed(&mut self) -> Result<LightSample> {
        Veml7700::read_light_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Veml7700<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, config: SensorConfig) -> Result<()> {
        self.write_u16_async(reg::ALS_CONF_0, config.encode_conf0())
            .await?;
        self.write_u16_async(reg::POWER_SAVING, config.power_saving.encode())
            .await?;
        self.config = config;
        Ok(())
    }

    /// Async twin of [`set_shutdown`](Self::set_shutdown).
    pub async fn set_shutdown_async(&mut self, shutdown: bool) -> Result<()> {
        let mut next = self.config;
        next.shutdown = shutdown;
        self.write_u16_async(reg::ALS_CONF_0, next.encode_conf0())
            .await?;
        self.config = next;
        Ok(())
    }

    /// Async twin of [`set_gain_and_integration`](Self::set_gain_and_integration).
    pub async fn set_gain_and_integration_async(
        &mut self,
        gain: Gain,
        integration_time: IntegrationTime,
    ) -> Result<()> {
        let mut next = self.config;
        next.gain = gain;
        next.integration_time = integration_time;
        self.write_u16_async(reg::ALS_CONF_0, next.encode_conf0())
            .await?;
        self.config = next;
        Ok(())
    }

    /// Async twin of [`set_power_saving`](Self::set_power_saving).
    pub async fn set_power_saving_async(&mut self, power_saving: PowerSaving) -> Result<()> {
        self.write_u16_async(reg::POWER_SAVING, power_saving.encode())
            .await?;
        self.config.power_saving = power_saving;
        Ok(())
    }

    /// Async twin of [`set_thresholds`](Self::set_thresholds).
    pub async fn set_thresholds_async(&mut self, low: u16, high: u16) -> Result<()> {
        if low > high {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16_async(reg::ALS_WL, low).await?;
        self.write_u16_async(reg::ALS_WH, high).await
    }

    /// Async twin of [`read_als_raw`](Self::read_als_raw).
    pub async fn read_als_raw_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::ALS).await
    }

    /// Async twin of [`read_white_raw`](Self::read_white_raw).
    pub async fn read_white_raw_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::WHITE).await
    }

    /// Async twin of [`read_interrupt_status`](Self::read_interrupt_status).
    pub async fn read_interrupt_status_async(&mut self) -> Result<InterruptStatus> {
        Ok(InterruptStatus {
            raw: self.read_u16_async(reg::ALS_INT).await?,
        })
    }

    /// Async twin of [`read_device_id`](Self::read_device_id).
    pub async fn read_device_id_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::ID).await
    }

    /// Async twin of [`read_light_fixed`](Self::read_light_fixed).
    pub async fn read_light_fixed_async(&mut self) -> Result<LightSample> {
        let als = self.read_als_raw_async().await?;
        let white = self.read_white_raw_async().await?;
        Ok(LightSample {
            millilux: raw_to_millilux(als, self.config.gain, self.config.integration_time),
            white_raw: Some(white),
        })
    }

    async fn read_u16_async(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf))
    }

    async fn write_u16_async(&mut self, register: u8, value: u16) -> Result<()> {
        let v = value.to_le_bytes();
        self.bus
            .write(self.address, &[register, v[0], v[1]])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAmbientLight for Veml7700<I> {
    async fn read_light_fixed_async(&mut self) -> Result<LightSample> {
        Veml7700::read_light_fixed_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolution_and_millilux_match_vishay_app_note_table() {
        // Vishay App Note 84323 Table 1 exact resolution spots
        assert_eq!(resolution_mlux_x10(Gain::X2, IntegrationTime::It800ms), 36); // 0.0036 lux/cnt
        assert_eq!(resolution_mlux_x10(Gain::X1, IntegrationTime::It100ms), 576); // 0.0576 lux/cnt
        assert_eq!(
            resolution_mlux_x10(Gain::X1_4, IntegrationTime::It100ms),
            2_304
        ); // 0.2304 lux/cnt
        assert_eq!(
            resolution_mlux_x10(Gain::X1_8, IntegrationTime::It25ms),
            18_432
        ); // 1.8432 lux/cnt

        assert_eq!(raw_to_millilux(0, Gain::X1, IntegrationTime::It100ms), 0);
        // 1000 * 57.6 mlux = 57_600 mlux (57.6 lux)
        assert_eq!(
            raw_to_millilux(1_000, Gain::X1, IntegrationTime::It100ms),
            57_600
        );
        // 100 * 3.6 mlux = 360 mlux
        assert_eq!(
            raw_to_millilux(100, Gain::X2, IntegrationTime::It800ms),
            360
        );
        // Full scale at X1_8 / 25 ms: 65_535 * 1843.2 mlux = 120_794_112 mlux (~120,794 lux)
        assert_eq!(
            raw_to_millilux(u16::MAX, Gain::X1_8, IntegrationTime::It25ms),
            120_794_112
        );
    }

    #[test]
    fn conf0_encoding_matches_datasheet_bit_positions() {
        let cfg = SensorConfig {
            gain: Gain::X1_8,                          // 0b10 << 11 = 0x1000
            integration_time: IntegrationTime::It25ms, // 0b1100 << 6 = 0x0300
            persistence: Persistence::Four,            // 0b10 << 4 = 0x0020
            interrupt_enable: true,                    // 0x0002
            shutdown: false,                           // 0x0000
            power_saving: PowerSaving::Mode2,
        };
        assert_eq!(cfg.encode_conf0(), 0x1322);
        assert_eq!(cfg.power_saving.encode(), 0x0003);
    }
}
