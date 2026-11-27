//! Generic, board-agnostic ams AS5600 12-bit contactless magnetic rotary encoder I2C driver
//! (`0x36` default 7-bit address).
//!
//! Status: `untested on board`.
//!
//! Reads raw and filtered 12-bit angles (`0..=4095`), converts counts to rounded centi-degrees
//! (`0..=35_999`) with pure 32-bit integer arithmetic, inspects magnet status, AGC, and CORDIC
//! magnitude diagnostics, reads and writes configuration (`CONF`), and programs angle range
//! registers (`ZPOS`, `MPOS`, `MANG`) with zero floating-point codegen, zero 64-bit divisions,
//! and zero steady-state heap allocations. Implements [`RotaryEncoder`] (and
//! [`AsyncRotaryEncoder`] under `feature = "async"`).
//!
//! Register addresses (`ZMCO = 0x00` through `BURN = 0xFF`), 12-bit big-endian angle and
//! magnitude registers, `STATUS` magnet flags (`MD`, `ML`, `MH`), and `CONF` bitfields follow
//! the ams AS5600 Datasheet (DS000365).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_encoder::AsyncRotaryEncoder;
pub use lemnos_contract_encoder::RotaryEncoder;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the AS5600 (`0x36`).
pub const DEFAULT_ADDRESS: u8 = 0x36;
/// Maximum valid 12-bit encoder count (`4095`, `0x0FFF`).
pub const MAX_RAW: u16 = 0x0FFF;
/// Bitmask for 12-bit angle, range, and magnitude register values (`0x0FFF`).
pub const RAW_MASK: u16 = 0x0FFF;

/// AS5600 register addresses and `STATUS` bit masks (ams AS5600 Datasheet, DS000365).
pub mod reg {
    /// OTP burn count (`ZMCO[1:0]`, read-only, `0..=3`).
    pub const ZMCO: u8 = 0x00;
    /// Zero position high byte (`ZPOS[11:8]`).
    pub const ZPOS_HI: u8 = 0x01;
    /// Zero position low byte (`ZPOS[7:0]`).
    pub const ZPOS_LO: u8 = 0x02;
    /// Maximum position high byte (`MPOS[11:8]`).
    pub const MPOS_HI: u8 = 0x03;
    /// Maximum position low byte (`MPOS[7:0]`).
    pub const MPOS_LO: u8 = 0x04;
    /// Maximum angle high byte (`MANG[11:8]`).
    pub const MANG_HI: u8 = 0x05;
    /// Maximum angle low byte (`MANG[7:0]`).
    pub const MANG_LO: u8 = 0x06;
    /// Configuration high byte (`CONF[13:8]`: `WD`, `FTH[2:0]`, `SF[1:0]`).
    pub const CONF_HI: u8 = 0x07;
    /// Configuration low byte (`CONF[7:0]`: `PWMF[1:0]`, `OUTS[1:0]`, `HYST[1:0]`, `PM[1:0]`).
    pub const CONF_LO: u8 = 0x08;
    /// Magnet status register (`MD` bit 5, `ML` bit 4, `MH` bit 3).
    pub const STATUS: u8 = 0x0B;
    /// Unscaled raw angle high byte (`RAW_ANGLE[11:8]`).
    pub const RAW_ANGLE_HI: u8 = 0x0C;
    /// Unscaled raw angle low byte (`RAW_ANGLE[7:0]`).
    pub const RAW_ANGLE_LO: u8 = 0x0D;
    /// Scaled and filtered angle high byte (`ANGLE[11:8]`).
    pub const ANGLE_HI: u8 = 0x0E;
    /// Scaled and filtered angle low byte (`ANGLE[7:0]`).
    pub const ANGLE_LO: u8 = 0x0F;
    /// Automatic gain control value (`0..=255` at 5 V, `0..=128` at 3.3 V).
    pub const AGC: u8 = 0x1A;
    /// CORDIC magnitude high byte (`MAGNITUDE[11:8]`).
    pub const MAGNITUDE_HI: u8 = 0x1B;
    /// CORDIC magnitude low byte (`MAGNITUDE[7:0]`).
    pub const MAGNITUDE_LO: u8 = 0x1C;
    /// OTP burn command register (`0x80` burn angle, `0x40` burn setting).
    pub const BURN: u8 = 0xFF;

    /// `STATUS` bit 5: magnet detected (`MD`).
    pub const STATUS_MD: u8 = 0x20;
    /// `STATUS` bit 4: AGC maximum gain overflow; magnet too weak (`ML`).
    pub const STATUS_ML: u8 = 0x10;
    /// `STATUS` bit 3: AGC minimum gain overflow; magnet too strong (`MH`).
    pub const STATUS_MH: u8 = 0x08;
}

/// Power mode (`CONF[1:0]`, `PM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PowerMode {
    /// Normal mode (`0b00`, power-on default).
    #[default]
    Normal = 0,
    /// Low-power mode 1 (`0b01`, 5 ms polling).
    Lpm1 = 1,
    /// Low-power mode 2 (`0b10`, 20 ms polling).
    Lpm2 = 2,
    /// Low-power mode 3 (`0b11`, 100 ms polling).
    Lpm3 = 3,
}

/// Output hysteresis (`CONF[3:2]`, `HYST`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Hysteresis {
    /// Hysteresis off (`0b00`, power-on default).
    #[default]
    Off = 0,
    /// 1 LSB hysteresis (`0b01`).
    Lsb1 = 1,
    /// 2 LSB hysteresis (`0b10`).
    Lsb2 = 2,
    /// 3 LSB hysteresis (`0b11`).
    Lsb3 = 3,
}

/// Output stage mode (`CONF[5:4]`, `OUTS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OutputStage {
    /// Analog full range from 0% to 100% between GND and VDD (`0b00`, power-on default).
    #[default]
    AnalogFull = 0,
    /// Analog reduced range from 10% to 90% between GND and VDD (`0b01`).
    AnalogReduced = 1,
    /// Digital PWM output (`0b10`).
    DigitalPwm = 2,
}

/// PWM output carrier frequency (`CONF[7:6]`, `PWMF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PwmFrequency {
    /// 115 Hz (`0b00`, power-on default).
    #[default]
    Hz115 = 0,
    /// 230 Hz (`0b01`).
    Hz230 = 1,
    /// 460 Hz (`0b10`).
    Hz460 = 2,
    /// 920 Hz (`0b11`).
    Hz920 = 3,
}

/// Slow filter response (`CONF[9:8]`, `SF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SlowFilter {
    /// 16x slow filter (`0b00`, power-on default).
    #[default]
    X16 = 0,
    /// 8x slow filter (`0b01`).
    X8 = 1,
    /// 4x slow filter (`0b10`).
    X4 = 2,
    /// 2x slow filter (`0b11`).
    X2 = 3,
}

/// Fast filter threshold (`CONF[12:10]`, `FTH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FastFilterThreshold {
    /// Slow filter only (`0b000`, power-on default).
    #[default]
    SlowOnly = 0,
    /// 6 LSBs (`0b001`).
    Lsb6 = 1,
    /// 7 LSBs (`0b010`).
    Lsb7 = 2,
    /// 9 LSBs (`0b011`).
    Lsb9 = 3,
    /// 18 LSBs (`0b100`).
    Lsb18 = 4,
    /// 21 LSBs (`0b101`).
    Lsb21 = 5,
    /// 24 LSBs (`0b110`).
    Lsb24 = 6,
    /// 10 LSBs (`0b111`).
    Lsb10 = 7,
}

/// Configuration register (`CONF_HI`/`CONF_LO`, `0x07..=0x08`) fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Config {
    /// Power mode (`CONF[1:0]`).
    pub power_mode: PowerMode,
    /// Hysteresis (`CONF[3:2]`).
    pub hysteresis: Hysteresis,
    /// Output stage (`CONF[5:4]`).
    pub output_stage: OutputStage,
    /// PWM frequency (`CONF[7:6]`).
    pub pwm_frequency: PwmFrequency,
    /// Slow filter (`CONF[9:8]`).
    pub slow_filter: SlowFilter,
    /// Fast filter threshold (`CONF[12:10]`).
    pub fast_filter: FastFilterThreshold,
    /// Watchdog enable (`CONF[13]`, enters LPM3 after 1 minute of stillness when `true`).
    pub watchdog: bool,
}

impl Config {
    /// Power-on default configuration (`CONF = 0x0000`).
    pub const fn new() -> Self {
        Self {
            power_mode: PowerMode::Normal,
            hysteresis: Hysteresis::Off,
            output_stage: OutputStage::AnalogFull,
            pwm_frequency: PwmFrequency::Hz115,
            slow_filter: SlowFilter::X16,
            fast_filter: FastFilterThreshold::SlowOnly,
            watchdog: false,
        }
    }

    /// Encodes the 14-bit configuration word (`CONF_HI` in bits `13..=8`, `CONF_LO` in `7..=0`).
    pub const fn encode(self) -> u16 {
        let pm = self.power_mode as u16;
        let hyst = (self.hysteresis as u16) << 2;
        let outs = (self.output_stage as u16) << 4;
        let pwmf = (self.pwm_frequency as u16) << 6;
        let sf = (self.slow_filter as u16) << 8;
        let fth = (self.fast_filter as u16) << 10;
        let wd = if self.watchdog { 1u16 << 13 } else { 0 };
        pm | hyst | outs | pwmf | sf | fth | wd
    }

    /// Decodes a 16-bit `CONF` register word (`CONF_HI << 8 | CONF_LO`).
    ///
    /// Reserved upper bits (`15..=14`) are ignored. Reserved `OUTS = 0b11` maps to
    /// [`OutputStage::AnalogFull`].
    pub const fn from_raw(raw: u16) -> Self {
        let power_mode = match raw & 0x03 {
            0 => PowerMode::Normal,
            1 => PowerMode::Lpm1,
            2 => PowerMode::Lpm2,
            _ => PowerMode::Lpm3,
        };
        let hysteresis = match (raw >> 2) & 0x03 {
            0 => Hysteresis::Off,
            1 => Hysteresis::Lsb1,
            2 => Hysteresis::Lsb2,
            _ => Hysteresis::Lsb3,
        };
        let output_stage = match (raw >> 4) & 0x03 {
            1 => OutputStage::AnalogReduced,
            2 => OutputStage::DigitalPwm,
            _ => OutputStage::AnalogFull,
        };
        let pwm_frequency = match (raw >> 6) & 0x03 {
            0 => PwmFrequency::Hz115,
            1 => PwmFrequency::Hz230,
            2 => PwmFrequency::Hz460,
            _ => PwmFrequency::Hz920,
        };
        let slow_filter = match (raw >> 8) & 0x03 {
            0 => SlowFilter::X16,
            1 => SlowFilter::X8,
            2 => SlowFilter::X4,
            _ => SlowFilter::X2,
        };
        let fast_filter = match (raw >> 10) & 0x07 {
            0 => FastFilterThreshold::SlowOnly,
            1 => FastFilterThreshold::Lsb6,
            2 => FastFilterThreshold::Lsb7,
            3 => FastFilterThreshold::Lsb9,
            4 => FastFilterThreshold::Lsb18,
            5 => FastFilterThreshold::Lsb21,
            6 => FastFilterThreshold::Lsb24,
            _ => FastFilterThreshold::Lsb10,
        };
        let watchdog = ((raw >> 13) & 0x01) != 0;
        Self {
            power_mode,
            hysteresis,
            output_stage,
            pwm_frequency,
            slow_filter,
            fast_filter,
            watchdog,
        }
    }

    /// Sets [`Config::power_mode`].
    pub const fn with_power_mode(mut self, power_mode: PowerMode) -> Self {
        self.power_mode = power_mode;
        self
    }

    /// Sets [`Config::hysteresis`].
    pub const fn with_hysteresis(mut self, hysteresis: Hysteresis) -> Self {
        self.hysteresis = hysteresis;
        self
    }

    /// Sets [`Config::output_stage`].
    pub const fn with_output_stage(mut self, output_stage: OutputStage) -> Self {
        self.output_stage = output_stage;
        self
    }

    /// Sets [`Config::pwm_frequency`].
    pub const fn with_pwm_frequency(mut self, pwm_frequency: PwmFrequency) -> Self {
        self.pwm_frequency = pwm_frequency;
        self
    }

    /// Sets [`Config::slow_filter`].
    pub const fn with_slow_filter(mut self, slow_filter: SlowFilter) -> Self {
        self.slow_filter = slow_filter;
        self
    }

    /// Sets [`Config::fast_filter`].
    pub const fn with_fast_filter(mut self, fast_filter: FastFilterThreshold) -> Self {
        self.fast_filter = fast_filter;
        self
    }

    /// Sets [`Config::watchdog`].
    pub const fn with_watchdog(mut self, watchdog: bool) -> Self {
        self.watchdog = watchdog;
        self
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded flags from the `STATUS` (`0x0B`) register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MagnetStatus(pub u8);

impl MagnetStatus {
    /// Bit 5 (`MD`): `true` when a magnet is detected.
    pub const fn magnet_detected(self) -> bool {
        (self.0 & reg::STATUS_MD) != 0
    }

    /// Bit 4 (`ML`): `true` when AGC reached maximum gain (magnet too weak).
    pub const fn magnet_too_weak(self) -> bool {
        (self.0 & reg::STATUS_ML) != 0
    }

    /// Bit 3 (`MH`): `true` when AGC reached minimum gain (magnet too strong).
    pub const fn magnet_too_strong(self) -> bool {
        (self.0 & reg::STATUS_MH) != 0
    }

    /// Returns `true` when a magnet is detected and neither too weak nor too strong.
    pub const fn is_in_range(self) -> bool {
        self.magnet_detected() && !self.magnet_too_weak() && !self.magnet_too_strong()
    }
}

/// Snapshot of AS5600 magnetic field diagnostics (`STATUS`, `AGC`, `MAGNITUDE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Diagnostics {
    /// Decoded `STATUS` (`0x0B`) magnet presence and strength flags.
    pub status: MagnetStatus,
    /// Automatic gain control reading (`AGC`, `0x1A`).
    pub agc: u8,
    /// 12-bit CORDIC magnitude (`MAGNITUDE`, `0x1B..=0x1C`, masked to `0..=4095`).
    pub magnitude: u16,
}

/// Converts a 12-bit AS5600 angle count (`raw & 0x0FFF`) to rounded centi-degrees
/// (`0..=35_999`, hundredths of a degree) using pure 32-bit integer arithmetic.
pub const fn raw_to_cdeg(raw: u16) -> u16 {
    lemnos_contract_encoder::raw_to_cdeg(raw & RAW_MASK, MAX_RAW)
}

/// Generic ams AS5600 12-bit magnetic rotary encoder I2C driver.
#[derive(Debug)]
pub struct As5600<I> {
    bus: I,
    address: u8,
}

impl<I> As5600<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` (`0x08..=0x77`) without touching
    /// hardware.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x36`) without touching hardware.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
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

impl<I: I2c> As5600<I> {
    fn read_u8(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn read_u16(&mut self, register_hi: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register_hi], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    fn write_u16(&mut self, register_hi: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[register_hi, hi, lo])
            .map_err(i2c_status)
    }

    /// Reads the `STATUS` (`0x0B`) magnet detection and field-strength flags.
    pub fn read_status(&mut self) -> Result<MagnetStatus> {
        Ok(MagnetStatus(self.read_u8(reg::STATUS)?))
    }

    /// Reads the unscaled 12-bit raw angle from `RAW_ANGLE` (`0x0C..=0x0D`), masked to `0..=4095`.
    pub fn read_raw_angle(&mut self) -> Result<u16> {
        Ok(self.read_u16(reg::RAW_ANGLE_HI)? & RAW_MASK)
    }

    /// Reads the filtered and scaled 12-bit angle from `ANGLE` (`0x0E..=0x0F`), masked to
    /// `0..=4095`.
    pub fn read_angle(&mut self) -> Result<u16> {
        Ok(self.read_u16(reg::ANGLE_HI)? & RAW_MASK)
    }

    /// Reads the filtered angle (`ANGLE`) converted to rounded centi-degrees (`0..=35_999`).
    pub fn read_angle_cdeg(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.read_angle()?))
    }

    /// Reads the unscaled raw angle (`RAW_ANGLE`) converted to rounded centi-degrees
    /// (`0..=35_999`).
    pub fn read_raw_angle_cdeg(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.read_raw_angle()?))
    }

    /// Reads the automatic gain control register (`AGC`, `0x1A`).
    pub fn read_agc(&mut self) -> Result<u8> {
        self.read_u8(reg::AGC)
    }

    /// Reads the 12-bit CORDIC magnitude from `MAGNITUDE` (`0x1B..=0x1C`), masked to `0..=4095`.
    pub fn read_magnitude(&mut self) -> Result<u16> {
        Ok(self.read_u16(reg::MAGNITUDE_HI)? & RAW_MASK)
    }

    /// Reads `STATUS`, `AGC`, and `MAGNITUDE` into a [`Diagnostics`] snapshot.
    pub fn read_diagnostics(&mut self) -> Result<Diagnostics> {
        let status = self.read_status()?;
        let agc = self.read_agc()?;
        let magnitude = self.read_magnitude()?;
        Ok(Diagnostics {
            status,
            agc,
            magnitude,
        })
    }

    /// Reads the OTP burn counter from `ZMCO` (`0x00`), masked to bits `1..=0` (`0..=3`).
    pub fn read_burn_count(&mut self) -> Result<u8> {
        Ok(self.read_u8(reg::ZMCO)? & 0x03)
    }

    /// Reads and decodes the configuration registers (`CONF_HI`/`CONF_LO`, `0x07..=0x08`).
    pub fn read_config(&mut self) -> Result<Config> {
        Ok(Config::from_raw(self.read_u16(reg::CONF_HI)?))
    }

    /// Encodes and writes `cfg` to `CONF_HI`/`CONF_LO` (`0x07..=0x08`).
    pub fn write_config(&mut self, cfg: Config) -> Result<()> {
        self.write_u16(reg::CONF_HI, cfg.encode())
    }

    /// Programs the 12-bit start position register (`ZPOS`, `0x01..=0x02`).
    ///
    /// Rejects `zpos > MAX_RAW` with `Err(Status::INVALID_ARGUMENT)` before touching the bus.
    pub fn set_zero_position(&mut self, zpos: u16) -> Result<()> {
        if zpos > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16(reg::ZPOS_HI, zpos)
    }

    /// Programs the 12-bit stop position register (`MPOS`, `0x03..=0x04`).
    ///
    /// Rejects `mpos > MAX_RAW` with `Err(Status::INVALID_ARGUMENT)` before touching the bus.
    pub fn set_max_position(&mut self, mpos: u16) -> Result<()> {
        if mpos > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16(reg::MPOS_HI, mpos)
    }

    /// Programs the 12-bit maximum angle register (`MANG`, `0x05..=0x06`).
    ///
    /// Rejects `mang > MAX_RAW` with `Err(Status::INVALID_ARGUMENT)` before touching the bus.
    pub fn set_max_angle(&mut self, mang: u16) -> Result<()> {
        if mang > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16(reg::MANG_HI, mang)
    }
}

impl<I: I2c> RotaryEncoder for As5600<I> {
    fn raw_angle(&mut self) -> Result<u16> {
        self.read_angle()
    }

    fn max_raw(&self) -> u16 {
        MAX_RAW
    }

    fn angle_cdeg(&mut self) -> Result<u16> {
        self.read_angle_cdeg()
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> As5600<I> {
    async fn read_u8_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn read_u16_async(&mut self, register_hi: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[register_hi], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    async fn write_u16_async(&mut self, register_hi: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.address, &[register_hi, hi, lo])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<MagnetStatus> {
        Ok(MagnetStatus(self.read_u8_async(reg::STATUS).await?))
    }

    /// Async twin of [`read_raw_angle`](Self::read_raw_angle).
    pub async fn read_raw_angle_async(&mut self) -> Result<u16> {
        Ok(self.read_u16_async(reg::RAW_ANGLE_HI).await? & RAW_MASK)
    }

    /// Async twin of [`read_angle`](Self::read_angle).
    pub async fn read_angle_async(&mut self) -> Result<u16> {
        Ok(self.read_u16_async(reg::ANGLE_HI).await? & RAW_MASK)
    }

    /// Async twin of [`read_angle_cdeg`](Self::read_angle_cdeg).
    pub async fn read_angle_cdeg_async(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.read_angle_async().await?))
    }

    /// Async twin of [`read_raw_angle_cdeg`](Self::read_raw_angle_cdeg).
    pub async fn read_raw_angle_cdeg_async(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.read_raw_angle_async().await?))
    }

    /// Async twin of [`read_agc`](Self::read_agc).
    pub async fn read_agc_async(&mut self) -> Result<u8> {
        self.read_u8_async(reg::AGC).await
    }

    /// Async twin of [`read_magnitude`](Self::read_magnitude).
    pub async fn read_magnitude_async(&mut self) -> Result<u16> {
        Ok(self.read_u16_async(reg::MAGNITUDE_HI).await? & RAW_MASK)
    }

    /// Async twin of [`read_diagnostics`](Self::read_diagnostics).
    pub async fn read_diagnostics_async(&mut self) -> Result<Diagnostics> {
        let status = self.read_status_async().await?;
        let agc = self.read_agc_async().await?;
        let magnitude = self.read_magnitude_async().await?;
        Ok(Diagnostics {
            status,
            agc,
            magnitude,
        })
    }

    /// Async twin of [`read_burn_count`](Self::read_burn_count).
    pub async fn read_burn_count_async(&mut self) -> Result<u8> {
        Ok(self.read_u8_async(reg::ZMCO).await? & 0x03)
    }

    /// Async twin of [`read_config`](Self::read_config).
    pub async fn read_config_async(&mut self) -> Result<Config> {
        Ok(Config::from_raw(self.read_u16_async(reg::CONF_HI).await?))
    }

    /// Async twin of [`write_config`](Self::write_config).
    pub async fn write_config_async(&mut self, cfg: Config) -> Result<()> {
        self.write_u16_async(reg::CONF_HI, cfg.encode()).await
    }

    /// Async twin of [`set_zero_position`](Self::set_zero_position).
    pub async fn set_zero_position_async(&mut self, zpos: u16) -> Result<()> {
        if zpos > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16_async(reg::ZPOS_HI, zpos).await
    }

    /// Async twin of [`set_max_position`](Self::set_max_position).
    pub async fn set_max_position_async(&mut self, mpos: u16) -> Result<()> {
        if mpos > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16_async(reg::MPOS_HI, mpos).await
    }

    /// Async twin of [`set_max_angle`](Self::set_max_angle).
    pub async fn set_max_angle_async(&mut self, mang: u16) -> Result<()> {
        if mang > MAX_RAW {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_u16_async(reg::MANG_HI, mang).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncRotaryEncoder for As5600<I> {
    async fn raw_angle_async(&mut self) -> Result<u16> {
        self.read_angle_async().await
    }

    fn max_raw(&self) -> u16 {
        MAX_RAW
    }

    async fn angle_cdeg_async(&mut self) -> Result<u16> {
        self.read_angle_cdeg_async().await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_default_builders_and_round_trip() {
        let def = Config::default();
        assert_eq!(def, Config::new());
        assert_eq!(def.encode(), 0x0000);
        assert_eq!(Config::from_raw(0x0000), def);

        let cfg = Config::new()
            .with_power_mode(PowerMode::Lpm3)
            .with_hysteresis(Hysteresis::Lsb2)
            .with_output_stage(OutputStage::DigitalPwm)
            .with_pwm_frequency(PwmFrequency::Hz920)
            .with_slow_filter(SlowFilter::X2)
            .with_fast_filter(FastFilterThreshold::Lsb10)
            .with_watchdog(true);

        // PM=3 (0x0003), HYST=2 (0x0008), OUTS=2 (0x0020), PWMF=3 (0x00C0),
        // SF=3 (0x0300), FTH=7 (0x1C00), WD=1 (0x2000) -> 0x3FEB.
        assert_eq!(cfg.encode(), 0x3FEB);
        assert_eq!(Config::from_raw(0x3FEB), cfg);
        // Reserved bits 15..=14 are ignored on decode.
        assert_eq!(Config::from_raw(0xFFEB), cfg);
        // Reserved OUTS=0b11 decodes to AnalogFull.
        assert_eq!(
            Config::from_raw(0x0030).output_stage,
            OutputStage::AnalogFull
        );
    }

    #[test]
    fn magnet_status_decodes_flags() {
        let none = MagnetStatus(0x00);
        assert!(!none.magnet_detected());
        assert!(!none.magnet_too_weak());
        assert!(!none.magnet_too_strong());
        assert!(!none.is_in_range());

        let good = MagnetStatus(reg::STATUS_MD);
        assert!(good.magnet_detected());
        assert!(!good.magnet_too_weak());
        assert!(!good.magnet_too_strong());
        assert!(good.is_in_range());

        let weak = MagnetStatus(reg::STATUS_MD | reg::STATUS_ML);
        assert!(weak.magnet_detected());
        assert!(weak.magnet_too_weak());
        assert!(!weak.magnet_too_strong());
        assert!(!weak.is_in_range());

        let strong = MagnetStatus(reg::STATUS_MD | reg::STATUS_MH);
        assert!(strong.magnet_detected());
        assert!(!strong.magnet_too_weak());
        assert!(strong.magnet_too_strong());
        assert!(!strong.is_in_range());
    }

    #[test]
    fn raw_to_cdeg_masks_upper_bits_and_scales_12_bit() {
        assert_eq!(raw_to_cdeg(0), 0);
        assert_eq!(raw_to_cdeg(1024), 9_000);
        assert_eq!(raw_to_cdeg(2048), 18_000);
        assert_eq!(raw_to_cdeg(3072), 27_000);
        assert_eq!(raw_to_cdeg(4095), 35_991);
        // Upper 4 reserved bits are masked off before scaling.
        assert_eq!(raw_to_cdeg(0xF000 | 1024), 9_000);
        assert_eq!(raw_to_cdeg(0xFFFF), 35_991);
    }
}
