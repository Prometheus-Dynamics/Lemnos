//! Generic, board-agnostic Dongwoon Anatech DW9807 10-bit I2C voice-coil motor (VCM) focus
//! actuator driver (`0x0C` default 7-bit address).
//!
//! Status: `untested on board`.
//!
//! Supports 10-bit position burst writes and readback (`0..=1023`), busy status polling,
//! power-down control, Smart Actuator Control (SAC) ringing-control configuration, and smooth
//! stepped ramping with zero floating-point codegen, zero 64-bit divisions, and zero steady-state
//! heap allocations. Implements [`FocusActuator`] and [`AsyncFocusActuator`].
//!
//! Register addresses (`CTL = 0x02`, `MSB = 0x03`, `LSB = 0x04`, `STATUS = 0x05`, `MODE = 0x06`,
//! `RESONANCE = 0x07`), control and status flags, SAC mode and prescale encodings, and 10-bit
//! DAC burst framing follow the Dongwoon Anatech DW9807 datasheet and Linux v6.12
//! `drivers/media/i2c/dw9807-vcm.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_focus::AsyncFocusActuator;
pub use lemnos_contract_focus::FocusActuator;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the DW9807 (`0x0C`).
pub const DEFAULT_ADDRESS: u8 = 0x0C;
/// Maximum valid 10-bit VCM DAC position code (`1023`, `0x03FF`).
pub const MAX_POSITION: u16 = 1023;
/// Maximum valid 6-bit resonance period code (`63`, `0x3F`).
pub const MAX_SACT: u8 = 63;

/// DW9807 register addresses and bit flags (DW9807 datasheet; Linux v6.12
/// `drivers/media/i2c/dw9807-vcm.c`).
pub mod reg {
    /// Control register (bit 0: power down, bit 1: ringing control enable).
    pub const CTL: u8 = 0x02;
    /// VCM position most-significant byte (`D[9:8]` in bits `1..=0`).
    pub const MSB: u8 = 0x03;
    /// VCM position least-significant byte (`D[7:0]`).
    pub const LSB: u8 = 0x04;
    /// Status register (bit 0: VCM busy flag).
    pub const STATUS: u8 = 0x05;
    /// Ringing mode register (`SAC[1:0]` in bits `6..=5`, `DIV[1:0]` in bits `1..=0`).
    pub const MODE: u8 = 0x06;
    /// Resonance period register (`SACT[5:0]` in bits `5..=0`).
    pub const RESONANCE: u8 = 0x07;

    /// `CTL` bit 0: puts the VCM driver into power-down mode when set.
    pub const CTL_POWER_DOWN: u8 = 0x01;
    /// `CTL` bit 1: enables Smart Actuator Control (ringing control) mode when set.
    pub const CTL_RING_EN: u8 = 0x02;
    /// `STATUS` bit 0: high while the actuator is moving or busy.
    pub const STATUS_BUSY: u8 = 0x01;
}

/// Smart Actuator Control (SAC) ringing-damping profile (`MODE[6:5]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SacMode {
    /// Direct mode (no SAC current shaping).
    Direct = 0,
    /// Smart Actuator Control mode 2.
    Sac2 = 1,
    /// Smart Actuator Control mode 3 (default).
    #[default]
    Sac3 = 2,
    /// Smart Actuator Control mode 4.
    Sac4 = 3,
}

/// Resonance period clock prescaler (`MODE[1:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Prescale {
    /// 2x period scaling (`DIV = 0b00`).
    Div2x = 0,
    /// 1x period scaling (`DIV = 0b01`, default).
    #[default]
    Div1x = 1,
    /// 1/2x period scaling (`DIV = 0b10`).
    DivHalf = 2,
    /// 1/4x period scaling (`DIV = 0b11`).
    DivQuarter = 3,
}

/// Ringing-control configuration written by [`Dw9807::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RingingConfig {
    /// Enables ringing control (`CTL_RING_EN`) and writes `MODE` and `RESONANCE` when `true`.
    pub enable: bool,
    /// SAC current-shaping profile (`MODE[6:5]`).
    pub sac_mode: SacMode,
    /// Resonance period prescaler (`MODE[1:0]`).
    pub prescale: Prescale,
    /// 6-bit resonance period code (`0..=63`, `RESONANCE[5:0]`).
    pub sact: u8,
}

impl RingingConfig {
    /// Ringing control disabled (direct mode) with default SAC/prescale fields.
    pub const fn disabled() -> Self {
        Self {
            enable: false,
            sac_mode: SacMode::Sac3,
            prescale: Prescale::Div1x,
            sact: 0x20,
        }
    }

    /// Encodes the `MODE` (`0x06`) register value from `sac_mode` and `prescale`.
    pub const fn encode_mode(self) -> u8 {
        ((self.sac_mode as u8) << 5) | (self.prescale as u8)
    }

    /// Validates `sact <= 63` and returns the `RESONANCE` (`0x07`) register value.
    pub const fn encode_resonance(self) -> Result<u8> {
        if self.sact > MAX_SACT {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(self.sact)
    }
}

impl Default for RingingConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

/// Encodes `CTL` (`0x02`) from power-down and ringing-enable flags.
pub const fn encode_ctl(power_down: bool, ring_enable: bool) -> u8 {
    let mut value = 0u8;
    if power_down {
        value |= reg::CTL_POWER_DOWN;
    }
    if ring_enable {
        value |= reg::CTL_RING_EN;
    }
    value
}

/// Encodes a 3-byte position burst write `[reg::MSB, msb, lsb]`.
///
/// Returns `Status::INVALID_ARGUMENT` if `position > MAX_POSITION`.
pub const fn encode_position(position: u16) -> Result<[u8; 3]> {
    if position > MAX_POSITION {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok([reg::MSB, (position >> 8) as u8, (position & 0xFF) as u8])
}

/// Decodes a 2-byte big-endian read from `reg::MSB..=reg::LSB` into a 10-bit position.
pub const fn decode_position(bytes: [u8; 2]) -> u16 {
    (((bytes[0] as u16) << 8) | (bytes[1] as u16)) & MAX_POSITION
}

/// Generic Dongwoon Anatech DW9807 10-bit I2C VCM focus actuator driver.
#[derive(Debug)]
pub struct Dw9807<I> {
    bus: I,
    address: u8,
    position: u16,
    powered_down: bool,
    ring_enabled: bool,
}

impl<I> Dw9807<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` (`0x08..=0x77`) without touching
    /// hardware.
    ///
    /// Returns `Status::INVALID_ARGUMENT` if `address` is outside the valid 7-bit range
    /// `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            position: 0,
            powered_down: false,
            ring_enabled: false,
        })
    }

    /// Creates a new driver at [`DEFAULT_ADDRESS`] (`0x0C`) without touching hardware.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            position: 0,
            powered_down: false,
            ring_enabled: false,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the last commanded 10-bit focus position (defaults to `0`).
    pub const fn position(&self) -> u16 {
        self.position
    }

    /// Returns `true` if the driver last placed the actuator in power-down mode.
    pub const fn is_powered_down(&self) -> bool {
        self.powered_down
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

impl<I: I2c> Dw9807<I> {
    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    /// Initializes the actuator: validates `ringing.sact <= 63`, wakes the chip, writes `MODE`,
    /// `RESONANCE`, and `CTL` with `CTL_RING_EN` when ringing control is enabled, and writes the
    /// cached position (`0` on a fresh instance).
    pub fn init(&mut self, ringing: RingingConfig) -> Result<()> {
        let resonance = ringing.encode_resonance()?;
        self.write_reg(reg::CTL, 0x00)?;
        self.powered_down = false;
        self.ring_enabled = false;
        if ringing.enable {
            self.write_reg(reg::MODE, ringing.encode_mode())?;
            self.write_reg(reg::RESONANCE, resonance)?;
            self.write_reg(reg::CTL, reg::CTL_RING_EN)?;
            self.ring_enabled = true;
        }
        self.set_position(self.position)
    }

    /// Enters (`down == true`) or exits (`down == false`) power-down mode while preserving
    /// `CTL_RING_EN`.
    pub fn set_power_down(&mut self, down: bool) -> Result<()> {
        let ctl = encode_ctl(down, self.ring_enabled);
        self.write_reg(reg::CTL, ctl)?;
        self.powered_down = down;
        Ok(())
    }

    /// Commands a 10-bit focus position (`0..=1023`) using a 3-byte burst write to `MSB`/`LSB`.
    ///
    /// Rejects `position > MAX_POSITION` with `Status::INVALID_ARGUMENT` before touching the bus.
    pub fn set_position(&mut self, position: u16) -> Result<()> {
        let pkt = encode_position(position)?;
        self.bus.write(self.address, &pkt).map_err(i2c_status)?;
        self.position = position;
        Ok(())
    }

    /// Reads the current 10-bit focus position from `MSB`/`LSB` (`0x03..=0x04`).
    pub fn read_position(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg::MSB], &mut buf)
            .map_err(i2c_status)?;
        Ok(decode_position(buf))
    }

    /// Reads `STATUS` (`0x05`) and returns `true` when `STATUS_BUSY` is set.
    pub fn is_busy(&mut self) -> Result<bool> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[reg::STATUS], &mut buf)
            .map_err(i2c_status)?;
        Ok((buf[0] & reg::STATUS_BUSY) != 0)
    }

    /// Ramps smoothly from the cached position to `target` in increments of `step`, waiting
    /// `step_delay_us` microseconds between consecutive steps.
    ///
    /// Rejects `target > MAX_POSITION` or `step == 0` with `Status::INVALID_ARGUMENT` before
    /// touching the bus or delay.
    pub fn ramp_to_position<D: DelayNs>(
        &mut self,
        target: u16,
        step: u16,
        step_delay_us: u32,
        delay: &mut D,
    ) -> Result<()> {
        if target > MAX_POSITION || step == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        while self.position != target {
            let next = if self.position < target {
                self.position.saturating_add(step).min(target)
            } else {
                self.position.saturating_sub(step).max(target)
            };
            self.set_position(next)?;
            if self.position != target && step_delay_us > 0 {
                delay.delay_us(step_delay_us);
            }
        }
        Ok(())
    }
}

impl<I: I2c> FocusActuator for Dw9807<I> {
    fn set_position(&mut self, position: u16) -> Result<()> {
        Dw9807::set_position(self, position)
    }

    fn position(&self) -> u16 {
        self.position
    }

    fn max_position(&self) -> u16 {
        MAX_POSITION
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Dw9807<I> {
    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, ringing: RingingConfig) -> Result<()> {
        let resonance = ringing.encode_resonance()?;
        self.write_reg_async(reg::CTL, 0x00).await?;
        self.powered_down = false;
        self.ring_enabled = false;
        if ringing.enable {
            self.write_reg_async(reg::MODE, ringing.encode_mode())
                .await?;
            self.write_reg_async(reg::RESONANCE, resonance).await?;
            self.write_reg_async(reg::CTL, reg::CTL_RING_EN).await?;
            self.ring_enabled = true;
        }
        self.set_position_async(self.position).await
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self, down: bool) -> Result<()> {
        let ctl = encode_ctl(down, self.ring_enabled);
        self.write_reg_async(reg::CTL, ctl).await?;
        self.powered_down = down;
        Ok(())
    }

    /// Async twin of [`set_position`](Self::set_position).
    pub async fn set_position_async(&mut self, position: u16) -> Result<()> {
        let pkt = encode_position(position)?;
        self.bus
            .write(self.address, &pkt)
            .await
            .map_err(i2c_status)?;
        self.position = position;
        Ok(())
    }

    /// Async twin of [`read_position`](Self::read_position).
    pub async fn read_position_async(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg::MSB], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(decode_position(buf))
    }

    /// Async twin of [`is_busy`](Self::is_busy).
    pub async fn is_busy_async(&mut self) -> Result<bool> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[reg::STATUS], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok((buf[0] & reg::STATUS_BUSY) != 0)
    }

    /// Async twin of [`ramp_to_position`](Self::ramp_to_position).
    pub async fn ramp_to_position_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        target: u16,
        step: u16,
        step_delay_us: u32,
        delay: &mut D,
    ) -> Result<()> {
        if target > MAX_POSITION || step == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        while self.position != target {
            let next = if self.position < target {
                self.position.saturating_add(step).min(target)
            } else {
                self.position.saturating_sub(step).max(target)
            };
            self.set_position_async(next).await?;
            if self.position != target && step_delay_us > 0 {
                delay.delay_us(step_delay_us).await;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFocusActuator for Dw9807<I> {
    async fn set_position_async(&mut self, position: u16) -> Result<()> {
        Dw9807::set_position_async(self, position).await
    }

    fn position(&self) -> u16 {
        self.position
    }

    fn max_position(&self) -> u16 {
        MAX_POSITION
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_enum_discriminants() {
        assert_eq!(SacMode::default(), SacMode::Sac3);
        assert_eq!(Prescale::default(), Prescale::Div1x);
        assert_eq!(SacMode::Direct as u8, 0);
        assert_eq!(SacMode::Sac2 as u8, 1);
        assert_eq!(SacMode::Sac3 as u8, 2);
        assert_eq!(SacMode::Sac4 as u8, 3);
        assert_eq!(Prescale::Div2x as u8, 0);
        assert_eq!(Prescale::Div1x as u8, 1);
        assert_eq!(Prescale::DivHalf as u8, 2);
        assert_eq!(Prescale::DivQuarter as u8, 3);

        let cfg = RingingConfig::default();
        assert!(!cfg.enable);
        assert_eq!(cfg.sac_mode, SacMode::Sac3);
        assert_eq!(cfg.prescale, Prescale::Div1x);
        assert!(cfg.sact <= MAX_SACT);
    }

    #[test]
    fn encodes_mode_resonance_and_ctl() {
        let cfg = RingingConfig {
            enable: true,
            sac_mode: SacMode::Sac3,
            prescale: Prescale::Div1x,
            sact: 0x20,
        };
        assert_eq!(cfg.encode_mode(), 0x41);
        assert_eq!(cfg.encode_resonance(), Ok(0x20));

        let cfg_sac4 = RingingConfig {
            enable: true,
            sac_mode: SacMode::Sac4,
            prescale: Prescale::DivQuarter,
            sact: 63,
        };
        assert_eq!(cfg_sac4.encode_mode(), 0x63);
        assert_eq!(cfg_sac4.encode_resonance(), Ok(63));

        let cfg_bad = RingingConfig { sact: 64, ..cfg };
        assert_eq!(cfg_bad.encode_resonance(), Err(Status::INVALID_ARGUMENT));

        assert_eq!(encode_ctl(false, false), 0x00);
        assert_eq!(encode_ctl(true, false), reg::CTL_POWER_DOWN);
        assert_eq!(encode_ctl(false, true), reg::CTL_RING_EN);
        assert_eq!(
            encode_ctl(true, true),
            reg::CTL_POWER_DOWN | reg::CTL_RING_EN
        );
    }

    #[test]
    fn encodes_and_decodes_10_bit_positions() {
        assert_eq!(encode_position(0), Ok([reg::MSB, 0x00, 0x00]));
        assert_eq!(encode_position(0x0123), Ok([reg::MSB, 0x01, 0x23]));
        assert_eq!(encode_position(MAX_POSITION), Ok([reg::MSB, 0x03, 0xFF]));
        assert_eq!(
            encode_position(MAX_POSITION + 1),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(encode_position(u16::MAX), Err(Status::INVALID_ARGUMENT));

        assert_eq!(decode_position([0x00, 0x00]), 0);
        assert_eq!(decode_position([0x01, 0x23]), 0x0123);
        assert_eq!(decode_position([0x03, 0xFF]), 1023);
        // Upper reserved bits in MSB are masked off.
        assert_eq!(decode_position([0xFC, 0x55]), 0x0055);
        assert_eq!(decode_position([0xFF, 0xFF]), 1023);
    }
}
