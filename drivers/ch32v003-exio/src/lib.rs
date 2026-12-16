//! Generic, board-agnostic WCH CH32V003 I2C I/O expander, PWM backlight, and 10-bit ADC bridge
//! driver (default 7-bit address `0x24`) over `embedded-hal` (and opt-in `embedded-hal-async`
//! under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! On display-carrier boards that pair a host MCU with an auxiliary CH32V003 running the EXIO
//! expander firmware at `0x24`, up to 8 GPIO lines (`EXIO0..=EXIO7`), one 8-bit hardware PWM
//! channel (commonly wired to the display backlight), and one 10-bit ADC channel are controlled
//! over I2C.
//!
//! Provenance: register addresses (`0x02` mode/direction bitmask, `0x03` output latch, `0x04`
//! input state, `0x05` PWM duty `0..=255`, `0x06` 10-bit ADC input, `0x07` RTC interrupt status)
//! are transcribed from the open-source `io_extension.{h,c}` / `custom_io_expander_ch32v003`
//! firmware protocol documentation.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_backlight::AsyncBacklightControl;
pub use lemnos_contract_backlight::BacklightControl;
#[cfg(feature = "async")]
pub use lemnos_contract_io_expander::AsyncIoExpander;
pub use lemnos_contract_io_expander::{IoExpander, PinDirection};
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the CH32V003 EXIO expander firmware.
pub const DEFAULT_ADDRESS: u8 = 0x24;

/// Number of expanded digital I/O pins (`0..=7`).
pub const NUM_PINS: u8 = 8;

/// CH32V003 EXIO 8-bit register addresses (`io_extension.h` / `custom_io_expander_ch32v003`).
pub mod reg {
    /// Pin direction / mode bitmask (`0` = input, `1` = output; `0xFF` = all outputs).
    pub const MODE: u8 = 0x02;
    /// Output level latch (`bit n` = `EXIOn` output state).
    pub const OUTPUT: u8 = 0x03;
    /// Sampled input levels (`bit n` = `EXIOn` input state).
    pub const INPUT: u8 = 0x04;
    /// Hardware PWM duty register (`0..=255`, typically display backlight).
    pub const PWM: u8 = 0x05;
    /// 10-bit ADC reading (2 bytes little-endian, `0..=1023`).
    pub const ADC: u8 = 0x06;
    /// Auxiliary RTC interrupt status register.
    pub const RTC_INT: u8 = 0x07;
}

/// Converts a percentage (`0..=100`, clamped at `100`) into an 8-bit PWM duty cycle (`0..=255`)
/// using pure integer rounding (zero float).
pub const fn percent_to_pwm(percent: u8) -> u8 {
    let p = if percent > 100 { 100 } else { percent };
    ((p as u16 * 255 + 50) / 100) as u8
}

/// Generic CH32V003 I2C EXIO expander + PWM backlight driver.
///
/// The driver caches `direction_mask` and `output_mask` locally so individual pin updates
/// (`set_pin`, `set_pin_direction`) write the updated bitmask in a single I2C transaction without
/// requiring read-back from write-only expander firmware registers.
#[derive(Debug)]
pub struct Ch32v003Exio<I> {
    bus: I,
    address: u8,
    direction_mask: u8,
    output_mask: u8,
    brightness: u8,
    inverted_pwm: bool,
}

impl<I> Ch32v003Exio<I> {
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
            direction_mask: 0x00,
            output_mask: 0x00,
            brightness: 0,
            inverted_pwm: false,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x24`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            direction_mask: 0x00,
            output_mask: 0x00,
            brightness: 0,
            inverted_pwm: false,
        }
    }

    /// Configures whether the backlight PWM register is active-low (`true` writes `255 - level`).
    pub const fn with_inverted_pwm(mut self, inverted: bool) -> Self {
        self.inverted_pwm = inverted;
        self
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Cached pin direction bitmask (`1` = output, `0` = input).
    pub const fn direction_mask(&self) -> u8 {
        self.direction_mask
    }

    /// Cached output latch bitmask.
    pub const fn output_mask(&self) -> u8 {
        self.output_mask
    }

    /// Last logical backlight brightness (`0..=255`).
    pub const fn brightness(&self) -> u8 {
        self.brightness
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

    const fn pin_mask(pin: u8) -> Result<u8> {
        if pin >= NUM_PINS {
            Err(Status::INVALID_ARGUMENT)
        } else {
            Ok(1u8 << pin)
        }
    }

    const fn brightness_to_duty(&self, level: u8) -> u8 {
        if self.inverted_pwm {
            u8::MAX - level
        } else {
            level
        }
    }
}

impl<I: I2c> Ch32v003Exio<I> {
    /// Initializes the expander with `direction_mask` (`1` = output, `0` = input) and
    /// `initial_output` latch values, writing [`reg::MODE`] then [`reg::OUTPUT`].
    pub fn init(&mut self, direction_mask: u8, initial_output: u8) -> Result<()> {
        self.set_direction_mask(direction_mask)?;
        self.write_output_mask(initial_output)
    }

    /// Writes the full 8-bit direction bitmask to [`reg::MODE`] (`0x02`; `1` = output, `0` = input).
    pub fn set_direction_mask(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::MODE, mask)?;
        self.direction_mask = mask;
        Ok(())
    }

    /// Configures a single pin (`0..=7`) as input or output in [`reg::MODE`].
    pub fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = match dir {
            PinDirection::Output => self.direction_mask | bit,
            PinDirection::Input => self.direction_mask & !bit,
        };
        self.set_direction_mask(next)
    }

    /// Writes all 8 output levels to [`reg::OUTPUT`] (`0x03`).
    pub fn write_output_mask(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::OUTPUT, mask)?;
        self.output_mask = mask;
        Ok(())
    }

    /// Drives one output pin (`0..=7`) high (`true`) or low (`false`) using the cached latch.
    pub fn set_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = if high {
            self.output_mask | bit
        } else {
            self.output_mask & !bit
        };
        self.write_output_mask(next)
    }

    /// Drives one output pin (`0..=7`) high.
    pub fn set_high(&mut self, pin: u8) -> Result<()> {
        self.set_pin(pin, true)
    }

    /// Drives one output pin (`0..=7`) low.
    pub fn set_low(&mut self, pin: u8) -> Result<()> {
        self.set_pin(pin, false)
    }

    /// Reads the 8-bit digital input state from [`reg::INPUT`] (`0x04`).
    pub fn read_input_mask(&mut self) -> Result<u8> {
        self.read_reg(reg::INPUT)
    }

    /// Reads a single input pin (`0..=7`), returning `true` when high.
    pub fn read_pin(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::pin_mask(pin)?;
        Ok(self.read_input_mask()? & bit != 0)
    }

    /// Writes a raw 8-bit duty cycle (`0..=255`) directly to [`reg::PWM`] (`0x05`).
    pub fn set_pwm_raw(&mut self, duty: u8) -> Result<()> {
        self.write_reg(reg::PWM, duty)
    }

    /// Sets logical backlight brightness (`0` = off, `255` = full), applying `inverted_pwm` if
    /// configured.
    pub fn set_brightness(&mut self, level: u8) -> Result<()> {
        let duty = self.brightness_to_duty(level);
        self.set_pwm_raw(duty)?;
        self.brightness = level;
        Ok(())
    }

    /// Sets logical backlight brightness from a percentage (`0..=100`, clamped at `100`) using
    /// pure integer scaling.
    pub fn set_brightness_percent(&mut self, percent: u8) -> Result<()> {
        self.set_brightness(percent_to_pwm(percent))
    }

    /// Reads the 10-bit ADC sample (`0..=1023`) from [`reg::ADC`] (`0x06`, 2 bytes little-endian).
    pub fn read_adc_raw(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg::ADC], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf) & 0x03FF)
    }

    /// Reads the auxiliary RTC interrupt status byte from [`reg::RTC_INT`] (`0x07`).
    pub fn read_rtc_int(&mut self) -> Result<u8> {
        self.read_reg(reg::RTC_INT)
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> BacklightControl for Ch32v003Exio<I> {
    fn set_brightness(&mut self, level: u8) -> Result<()> {
        Ch32v003Exio::set_brightness(self, level)
    }
}

impl<I: I2c> IoExpander for Ch32v003Exio<I> {
    fn pin_count(&self) -> u8 {
        NUM_PINS
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Ch32v003Exio::set_pin_direction(self, pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        Ch32v003Exio::set_direction_mask(self, output_mask as u8)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        Ch32v003Exio::set_pin(self, pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        Ch32v003Exio::read_pin(self, pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        Ch32v003Exio::write_output_mask(self, mask as u8)
    }

    fn read_port(&mut self) -> Result<u16> {
        Ch32v003Exio::read_input_mask(self).map(u16::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ch32v003Exio<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, direction_mask: u8, initial_output: u8) -> Result<()> {
        self.set_direction_mask_async(direction_mask).await?;
        self.write_output_mask_async(initial_output).await
    }

    /// Async twin of [`set_direction_mask`](Self::set_direction_mask).
    pub async fn set_direction_mask_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::MODE, mask).await?;
        self.direction_mask = mask;
        Ok(())
    }

    /// Async twin of [`set_pin_direction`](Self::set_pin_direction).
    pub async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = match dir {
            PinDirection::Output => self.direction_mask | bit,
            PinDirection::Input => self.direction_mask & !bit,
        };
        self.set_direction_mask_async(next).await
    }

    /// Async twin of [`write_output_mask`](Self::write_output_mask).
    pub async fn write_output_mask_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::OUTPUT, mask).await?;
        self.output_mask = mask;
        Ok(())
    }

    /// Async twin of [`set_pin`](Self::set_pin).
    pub async fn set_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = if high {
            self.output_mask | bit
        } else {
            self.output_mask & !bit
        };
        self.write_output_mask_async(next).await
    }

    /// Async twin of [`set_high`](Self::set_high).
    pub async fn set_high_async(&mut self, pin: u8) -> Result<()> {
        self.set_pin_async(pin, true).await
    }

    /// Async twin of [`set_low`](Self::set_low).
    pub async fn set_low_async(&mut self, pin: u8) -> Result<()> {
        self.set_pin_async(pin, false).await
    }

    /// Async twin of [`read_input_mask`](Self::read_input_mask).
    pub async fn read_input_mask_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::INPUT).await
    }

    /// Async twin of [`read_pin`](Self::read_pin).
    pub async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::pin_mask(pin)?;
        Ok(self.read_input_mask_async().await? & bit != 0)
    }

    /// Async twin of [`set_pwm_raw`](Self::set_pwm_raw).
    pub async fn set_pwm_raw_async(&mut self, duty: u8) -> Result<()> {
        self.write_reg_async(reg::PWM, duty).await
    }

    /// Async twin of [`set_brightness`](Self::set_brightness).
    pub async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        let duty = self.brightness_to_duty(level);
        self.set_pwm_raw_async(duty).await?;
        self.brightness = level;
        Ok(())
    }

    /// Async twin of [`set_brightness_percent`](Self::set_brightness_percent).
    pub async fn set_brightness_percent_async(&mut self, percent: u8) -> Result<()> {
        self.set_brightness_async(percent_to_pwm(percent)).await
    }

    /// Async twin of [`read_adc_raw`](Self::read_adc_raw).
    pub async fn read_adc_raw_async(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.address, &[reg::ADC], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_le_bytes(buf) & 0x03FF)
    }

    /// Async twin of [`read_rtc_int`](Self::read_rtc_int).
    pub async fn read_rtc_int_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::RTC_INT).await
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .await
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBacklightControl for Ch32v003Exio<I> {
    async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        Ch32v003Exio::set_brightness_async(self, level).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncIoExpander for Ch32v003Exio<I> {
    fn pin_count(&self) -> u8 {
        NUM_PINS
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Ch32v003Exio::set_pin_direction_async(self, pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        Ch32v003Exio::set_direction_mask_async(self, output_mask as u8).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        Ch32v003Exio::set_pin_async(self, pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        Ch32v003Exio::read_pin_async(self, pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        Ch32v003Exio::write_output_mask_async(self, mask as u8).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        Ch32v003Exio::read_input_mask_async(self)
            .await
            .map(u16::from)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_to_pwm_scales_and_clamps_without_float() {
        assert_eq!(percent_to_pwm(0), 0);
        assert_eq!(percent_to_pwm(50), 128);
        assert_eq!(percent_to_pwm(100), 255);
        assert_eq!(percent_to_pwm(200), 255);
    }
}
