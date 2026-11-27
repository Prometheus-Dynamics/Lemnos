//! Generic, board-agnostic Texas Instruments TCA9554 / PCA9554 (`0x20..=0x27`) and
//! TCA9554A / PCA9554A (`0x38..=0x3F`) 8-bit I2C GPIO expander driver over `embedded-hal` (and
//! opt-in `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Register addresses (`0x00` input port, `0x01` output port, `0x02` polarity inversion, `0x03`
//! configuration), reset defaults (`OUTPUT = 0xFF`, `POLARITY = 0x00`, `CONFIG = 0xFF` all
//! inputs), and glitch-free initialization order (writing `OUTPUT_PORT` before `CONFIGURATION`)
//! follow the Texas Instruments TCA9554 (SCPS233) and TCA9554A (SCPS200) datasheets.
//!
//! Implements [`IoExpander`] (and [`AsyncIoExpander`] under `feature = "async"`), translating
//! between the contract's `1 = output` direction mask and the hardware's `1 = input`
//! `CONFIGURATION` register.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_io_expander::AsyncIoExpander;
pub use lemnos_contract_io_expander::{IoExpander, PinDirection};
pub use lemnos_core::{Result, Status};

/// Base 7-bit I2C address of TCA9554 / PCA9554 (`A2=0, A1=0, A0=0`).
pub const ADDR_BASE: u8 = 0x20;
/// Highest 7-bit I2C address of TCA9554 / PCA9554 (`A2=1, A1=1, A0=1`).
pub const ADDR_MAX: u8 = 0x27;

/// Base 7-bit I2C address of TCA9554A / PCA9554A (`A2=0, A1=0, A0=0`).
pub const ADDR_A_BASE: u8 = 0x38;
/// Highest 7-bit I2C address of TCA9554A / PCA9554A (`A2=1, A1=1, A0=1`).
pub const ADDR_A_MAX: u8 = 0x3F;

/// Default 7-bit I2C address ([`ADDR_BASE`] = `0x20`).
pub const DEFAULT_ADDRESS: u8 = ADDR_BASE;

/// Number of GPIO pins (`P0..=P7`).
pub const NUM_PINS: u8 = 8;

/// Whether `address` is a valid 7-bit TCA9554 (`0x20..=0x27`) or TCA9554A (`0x38..=0x3F`)
/// address.
pub const fn is_valid_address(address: u8) -> bool {
    (address >= ADDR_BASE && address <= ADDR_MAX)
        || (address >= ADDR_A_BASE && address <= ADDR_A_MAX)
}

/// TI TCA9554 / TCA9554A 8-bit command-byte register addresses (TI SCPS233 / SCPS200).
pub mod reg {
    /// Input port register (read-only sampled pin levels).
    pub const INPUT_PORT: u8 = 0x00;
    /// Output port register (read/write latch; reset default `0xFF`).
    pub const OUTPUT_PORT: u8 = 0x01;
    /// Polarity inversion register (`1` = invert input bit; reset default `0x00`).
    pub const POLARITY_INVERSION: u8 = 0x02;
    /// Configuration register (`1` = input, `0` = output; reset default `0xFF`).
    pub const CONFIGURATION: u8 = 0x03;
}

/// Generic TI TCA9554 / PCA9554 / TCA9554A 8-bit I2C GPIO expander driver.
#[derive(Debug)]
pub struct Tca9554<I> {
    bus: I,
    address: u8,
    output_latch: u8,
    polarity: u8,
    /// Cached hardware `CONFIGURATION` register (`1` = input, `0` = output).
    config: u8,
}

impl<I> Tca9554<I> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x20..=0x27` or `0x38..=0x3F`) initialized
    /// with power-on defaults (`OUTPUT = 0xFF`, `POLARITY = 0x00`, `CONFIG = 0xFF` all inputs),
    /// without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside both valid TCA9554 / TCA9554A ranges.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            output_latch: 0xFF,
            polarity: 0x00,
            config: 0xFF,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x20`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            output_latch: 0xFF,
            polarity: 0x00,
            config: 0xFF,
        }
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Cached `OUTPUT_PORT` latch value.
    pub const fn output_latch(&self) -> u8 {
        self.output_latch
    }

    /// Cached `POLARITY_INVERSION` register value.
    pub const fn polarity_mask(&self) -> u8 {
        self.polarity
    }

    /// Cached hardware `CONFIGURATION` register (`1` = input, `0` = output).
    pub const fn config_mask(&self) -> u8 {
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

    const fn pin_mask(pin: u8) -> Result<u8> {
        if pin >= NUM_PINS {
            Err(Status::INVALID_ARGUMENT)
        } else {
            Ok(1u8 << pin)
        }
    }
}

impl<I: I2c> Tca9554<I> {
    /// Reads `OUTPUT_PORT`, `POLARITY_INVERSION`, and `CONFIGURATION` from hardware into the
    /// local cache (useful when attaching to an already-configured expander).
    pub fn sync_from_hardware(&mut self) -> Result<()> {
        self.output_latch = self.read_reg(reg::OUTPUT_PORT)?;
        self.polarity = self.read_reg(reg::POLARITY_INVERSION)?;
        self.config = self.read_reg(reg::CONFIGURATION)?;
        Ok(())
    }

    /// Glitch-free initialization: writes `initial_output` to `OUTPUT_PORT` and `0x00` to
    /// `POLARITY_INVERSION` BEFORE applying `output_dir_mask` (`1` = output, `0` = input) to
    /// `CONFIGURATION`.
    pub fn init(&mut self, output_dir_mask: u8, initial_output: u8) -> Result<()> {
        self.write_output_port(initial_output)?;
        self.set_polarity_inversion(0x00)?;
        self.set_output_direction_mask(output_dir_mask)
    }

    /// Reads the sampled 8-bit `INPUT_PORT` (`0x00`).
    pub fn read_input_port(&mut self) -> Result<u8> {
        self.read_reg(reg::INPUT_PORT)
    }

    /// Samples a single pin (`0..=7`) from `INPUT_PORT`, returning `true` when high.
    pub fn read_pin(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::pin_mask(pin)?;
        Ok(self.read_input_port()? & bit != 0)
    }

    /// Writes the full 8-bit `OUTPUT_PORT` latch (`0x01`).
    pub fn write_output_port(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::OUTPUT_PORT, mask)?;
        self.output_latch = mask;
        Ok(())
    }

    /// Drives one pin (`0..=7`) high (`true`) or low (`false`) in `OUTPUT_PORT`.
    pub fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = if high {
            self.output_latch | bit
        } else {
            self.output_latch & !bit
        };
        self.write_output_port(next)
    }

    /// Drives one output pin (`0..=7`) high.
    pub fn set_high(&mut self, pin: u8) -> Result<()> {
        self.write_pin(pin, true)
    }

    /// Drives one output pin (`0..=7`) low.
    pub fn set_low(&mut self, pin: u8) -> Result<()> {
        self.write_pin(pin, false)
    }

    /// Writes `POLARITY_INVERSION` (`0x02`; `1` = invert corresponding `INPUT_PORT` bit).
    pub fn set_polarity_inversion(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::POLARITY_INVERSION, mask)?;
        self.polarity = mask;
        Ok(())
    }

    /// Writes raw hardware `CONFIGURATION` (`0x03`; `1` = input, `0` = output).
    pub fn set_config_mask(&mut self, input_mask: u8) -> Result<()> {
        self.write_reg(reg::CONFIGURATION, input_mask)?;
        self.config = input_mask;
        Ok(())
    }

    /// Sets port direction using `1 = output, 0 = input` convention (writes `!output_mask` to
    /// hardware `CONFIGURATION`).
    pub fn set_output_direction_mask(&mut self, output_mask: u8) -> Result<()> {
        self.set_config_mask(!output_mask)
    }

    /// Configures a single pin (`0..=7`) as input or output.
    pub fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = match dir {
            PinDirection::Input => self.config | bit,
            PinDirection::Output => self.config & !bit,
        };
        self.set_config_mask(next)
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

impl<I: I2c> IoExpander for Tca9554<I> {
    fn pin_count(&self) -> u8 {
        NUM_PINS
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Tca9554::set_pin_direction(self, pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        Tca9554::set_output_direction_mask(self, output_mask as u8)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        Tca9554::write_pin(self, pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        Tca9554::read_pin(self, pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        Tca9554::write_output_port(self, mask as u8)
    }

    fn read_port(&mut self) -> Result<u16> {
        Tca9554::read_input_port(self).map(u16::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Tca9554<I> {
    /// Async twin of [`sync_from_hardware`](Self::sync_from_hardware).
    pub async fn sync_from_hardware_async(&mut self) -> Result<()> {
        self.output_latch = self.read_reg_async(reg::OUTPUT_PORT).await?;
        self.polarity = self.read_reg_async(reg::POLARITY_INVERSION).await?;
        self.config = self.read_reg_async(reg::CONFIGURATION).await?;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, output_dir_mask: u8, initial_output: u8) -> Result<()> {
        self.write_output_port_async(initial_output).await?;
        self.set_polarity_inversion_async(0x00).await?;
        self.set_output_direction_mask_async(output_dir_mask).await
    }

    /// Async twin of [`read_input_port`](Self::read_input_port).
    pub async fn read_input_port_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::INPUT_PORT).await
    }

    /// Async twin of [`read_pin`](Self::read_pin).
    pub async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::pin_mask(pin)?;
        Ok(self.read_input_port_async().await? & bit != 0)
    }

    /// Async twin of [`write_output_port`](Self::write_output_port).
    pub async fn write_output_port_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::OUTPUT_PORT, mask).await?;
        self.output_latch = mask;
        Ok(())
    }

    /// Async twin of [`write_pin`](Self::write_pin).
    pub async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = if high {
            self.output_latch | bit
        } else {
            self.output_latch & !bit
        };
        self.write_output_port_async(next).await
    }

    /// Async twin of [`set_high`](Self::set_high).
    pub async fn set_high_async(&mut self, pin: u8) -> Result<()> {
        self.write_pin_async(pin, true).await
    }

    /// Async twin of [`set_low`](Self::set_low).
    pub async fn set_low_async(&mut self, pin: u8) -> Result<()> {
        self.write_pin_async(pin, false).await
    }

    /// Async twin of [`set_polarity_inversion`](Self::set_polarity_inversion).
    pub async fn set_polarity_inversion_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::POLARITY_INVERSION, mask).await?;
        self.polarity = mask;
        Ok(())
    }

    /// Async twin of [`set_config_mask`](Self::set_config_mask).
    pub async fn set_config_mask_async(&mut self, input_mask: u8) -> Result<()> {
        self.write_reg_async(reg::CONFIGURATION, input_mask).await?;
        self.config = input_mask;
        Ok(())
    }

    /// Async twin of [`set_output_direction_mask`](Self::set_output_direction_mask).
    pub async fn set_output_direction_mask_async(&mut self, output_mask: u8) -> Result<()> {
        self.set_config_mask_async(!output_mask).await
    }

    /// Async twin of [`set_pin_direction`](Self::set_pin_direction).
    pub async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::pin_mask(pin)?;
        let next = match dir {
            PinDirection::Input => self.config | bit,
            PinDirection::Output => self.config & !bit,
        };
        self.set_config_mask_async(next).await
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncIoExpander for Tca9554<I> {
    fn pin_count(&self) -> u8 {
        NUM_PINS
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Tca9554::set_pin_direction_async(self, pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        Tca9554::set_output_direction_mask_async(self, output_mask as u8).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        Tca9554::write_pin_async(self, pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        Tca9554::read_pin_async(self, pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        Tca9554::write_output_port_async(self, mask as u8).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        Tca9554::read_input_port_async(self).await.map(u16::from)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tca9554_and_tca9554a_address_ranges() {
        for a in ADDR_BASE..=ADDR_MAX {
            assert!(is_valid_address(a));
        }
        for a in ADDR_A_BASE..=ADDR_A_MAX {
            assert!(is_valid_address(a));
        }
        assert!(!is_valid_address(0x1F));
        assert!(!is_valid_address(0x28));
        assert!(!is_valid_address(0x37));
        assert!(!is_valid_address(0x40));
    }
}
