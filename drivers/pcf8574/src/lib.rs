//! Generic, board-agnostic Texas Instruments PCF8574 (`0x20..=0x27`) and PCF8574A (`0x38..=0x3F`)
//! 8-bit quasi-bidirectional I2C I/O expander driver over `embedded-hal` (and opt-in
//! `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Registerless 1-byte read/write framing, power-on high state (`0xFF`), and quasi-bidirectional
//! I/O behavior follow the TI PCF8574 Datasheet (SCPS068J).
//!
//! The PCF8574 has no internal register addresses. A write sends one port byte and a read samples
//! one port byte. Every pin configured as an input must keep its output latch bit set to `1` so
//! external circuitry can pull the line low without bus contention. This driver tracks
//! `output_mask` and `output_levels` in memory and computes the wire byte with
//! [`compute_wire_byte`], keeping every input bit high on every masked write.
//!
//! Implements [`IoExpander`] (and [`AsyncIoExpander`] under `feature = "async"`).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_io_expander::AsyncIoExpander;
pub use lemnos_contract_io_expander::{IoExpander, PinDirection};
pub use lemnos_core::{Result, Status};

/// Base 7-bit I2C address of PCF8574 (`A2=0, A1=0, A0=0`).
pub const BASE_ADDRESS: u8 = 0x20;
/// Highest 7-bit I2C address of PCF8574 (`A2=1, A1=1, A0=1`).
pub const MAX_ADDRESS: u8 = 0x27;
/// Base 7-bit I2C address of PCF8574A (`A2=0, A1=0, A0=0`).
pub const ALT_BASE_ADDRESS: u8 = 0x38;
/// Highest 7-bit I2C address of PCF8574A (`A2=1, A1=1, A0=1`).
pub const ALT_MAX_ADDRESS: u8 = 0x3F;
/// Default 7-bit I2C address ([`BASE_ADDRESS`] = `0x20`).
pub const DEFAULT_ADDRESS: u8 = 0x20;
/// Number of quasi-bidirectional GPIO pins (`P0..=P7`).
pub const PIN_COUNT: u8 = 8;

/// Returns `true` when `addr` is in the valid PCF8574 (`0x20..=0x27`) or PCF8574A (`0x38..=0x3F`)
/// 7-bit I2C address range.
pub const fn is_valid_address(addr: u8) -> bool {
    (addr >= BASE_ADDRESS && addr <= MAX_ADDRESS)
        || (addr >= ALT_BASE_ADDRESS && addr <= ALT_MAX_ADDRESS)
}

/// Silicon variant selected by the 7-bit I2C address range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Variant {
    /// Standard PCF8574 (`0x20..=0x27`).
    Pcf8574,
    /// Alternate-address PCF8574A (`0x38..=0x3F`).
    Pcf8574A,
}

impl Variant {
    /// Returns the device variant for a valid 7-bit address, or `None` if out of range.
    pub const fn from_address(addr: u8) -> Option<Self> {
        if addr >= BASE_ADDRESS && addr <= MAX_ADDRESS {
            Some(Self::Pcf8574)
        } else if addr >= ALT_BASE_ADDRESS && addr <= ALT_MAX_ADDRESS {
            Some(Self::Pcf8574A)
        } else {
            None
        }
    }
}

/// Computes the 8-bit port latch byte sent on the I2C bus.
///
/// Output pins (`bit == 1` in `output_mask`) take their level from `output_levels`.
/// Input pins (`bit == 0` in `output_mask`) are always forced to `1` so the quasi-bidirectional
/// weak pull-up releases the line for external drivers.
pub const fn compute_wire_byte(output_mask: u8, output_levels: u8) -> u8 {
    (output_levels & output_mask) | !output_mask
}

/// Generic TI PCF8574 / PCF8574A 8-bit quasi-bidirectional I2C I/O expander driver.
#[derive(Debug)]
pub struct Pcf8574<I> {
    bus: I,
    address: u8,
    /// Direction mask (`1` = output, `0` = input; power-on default `0x00` all inputs).
    output_mask: u8,
    /// Commanded output levels (power-on default `0xFF` all high).
    output_levels: u8,
}

impl<I> Pcf8574<I> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x20..=0x27` or `0x38..=0x3F`) with
    /// power-on shadows (`output_mask = 0x00`, `output_levels = 0xFF`), without touching
    /// hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside both valid address ranges.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            output_mask: 0x00,
            output_levels: 0xFF,
        })
    }

    /// Creates a PCF8574 driver at [`DEFAULT_ADDRESS`] (`0x20`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            output_mask: 0x00,
            output_levels: 0xFF,
        }
    }

    /// Creates a PCF8574A driver at [`ALT_BASE_ADDRESS`] (`0x38`).
    pub const fn with_address_a(bus: I) -> Self {
        Self {
            bus,
            address: ALT_BASE_ADDRESS,
            output_mask: 0x00,
            output_levels: 0xFF,
        }
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// The silicon variant implied by [`address`](Self::address).
    pub const fn variant(&self) -> Variant {
        if self.address >= ALT_BASE_ADDRESS {
            Variant::Pcf8574A
        } else {
            Variant::Pcf8574
        }
    }

    /// Shadow of the pin direction mask (`1` = output, `0` = input).
    pub const fn output_mask(&self) -> u8 {
        self.output_mask
    }

    /// Shadow of the commanded output levels.
    pub const fn output_levels(&self) -> u8 {
        self.output_levels
    }

    /// The byte written to the bus for the current shadows (`compute_wire_byte`).
    pub const fn wire_byte(&self) -> u8 {
        compute_wire_byte(self.output_mask, self.output_levels)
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

    const fn validate_pin(pin: u8) -> Result<u8> {
        if pin >= PIN_COUNT {
            Err(Status::INVALID_ARGUMENT)
        } else {
            Ok(1u8 << pin)
        }
    }
}

impl<I: I2c> Pcf8574<I> {
    /// Initializes pin directions and output levels in a single 1-byte I2C write.
    ///
    /// Input bits (`0` in `output_mask`) are forced high on the wire. Leaves shadows unchanged
    /// on bus error.
    pub fn init(&mut self, output_mask: u8, initial_outputs: u8) -> Result<()> {
        let wire = compute_wire_byte(output_mask, initial_outputs);
        self.write_wire(wire)?;
        self.output_mask = output_mask;
        self.output_levels = initial_outputs;
        Ok(())
    }

    /// Configures a single `pin` (`0..=7`) as input or output and updates the port latch.
    ///
    /// Switching an output pin to input immediately drives its latch bit to `1` on the wire so
    /// external drivers can pull it low. Leaves shadows unchanged on bus error.
    pub fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next_mask = match dir {
            PinDirection::Output => self.output_mask | bit,
            PinDirection::Input => self.output_mask & !bit,
        };
        let wire = compute_wire_byte(next_mask, self.output_levels);
        self.write_wire(wire)?;
        self.output_mask = next_mask;
        Ok(())
    }

    /// Sets all 8 pin directions (`bit n = 1` output, `bit n = 0` input) and updates the port
    /// latch.
    ///
    /// Input bits are immediately driven high on the wire. Leaves shadows unchanged on bus error.
    pub fn set_port_direction(&mut self, output_mask: u8) -> Result<()> {
        let wire = compute_wire_byte(output_mask, self.output_levels);
        self.write_wire(wire)?;
        self.output_mask = output_mask;
        Ok(())
    }

    /// Sets a single `pin` (`0..=7`) high (`true`) or low (`false`) in `output_levels` and writes
    /// the masked wire byte.
    ///
    /// Input pins remain `1` on the wire. Leaves shadows unchanged on bus error.
    pub fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next_levels = if high {
            self.output_levels | bit
        } else {
            self.output_levels & !bit
        };
        let wire = compute_wire_byte(self.output_mask, next_levels);
        self.write_wire(wire)?;
        self.output_levels = next_levels;
        Ok(())
    }

    /// Sets `output_levels` to `levels` and writes the masked wire byte.
    ///
    /// Input pins remain `1` on the wire even when their bit in `levels` is `0`. Leaves shadows
    /// unchanged on bus error.
    pub fn write_port(&mut self, levels: u8) -> Result<()> {
        let wire = compute_wire_byte(self.output_mask, levels);
        self.write_wire(wire)?;
        self.output_levels = levels;
        Ok(())
    }

    /// Atomically updates only the bits of `output_levels` selected by `mask` to `values` and
    /// writes the masked wire byte.
    ///
    /// Input pins remain `1` on the wire. Leaves shadows unchanged on bus error.
    pub fn write_masked(&mut self, mask: u8, values: u8) -> Result<()> {
        let next_levels = (self.output_levels & !mask) | (values & mask);
        let wire = compute_wire_byte(self.output_mask, next_levels);
        self.write_wire(wire)?;
        self.output_levels = next_levels;
        Ok(())
    }

    /// Samples all 8 port pins in a single 1-byte I2C read.
    pub fn read_port(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus.read(self.address, &mut buf).map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Samples a single `pin` (`0..=7`), returning `true` when high.
    pub fn read_pin(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::validate_pin(pin)?;
        let port = self.read_port()?;
        Ok((port & bit) != 0)
    }

    /// Samples all 8 port pins and masks the result with `mask`.
    pub fn read_masked(&mut self, mask: u8) -> Result<u8> {
        Ok(self.read_port()? & mask)
    }

    /// Writes `byte` directly to the port latch without applying `output_mask`.
    ///
    /// Updates `output_levels` to `byte` after the transfer succeeds. Leaves shadows unchanged on
    /// bus error. Callers using raw open-drain writes are responsible for keeping input pin bits
    /// set to `1`.
    pub fn write_raw(&mut self, byte: u8) -> Result<()> {
        self.write_wire(byte)?;
        self.output_levels = byte;
        Ok(())
    }

    fn write_wire(&mut self, byte: u8) -> Result<()> {
        self.bus.write(self.address, &[byte]).map_err(i2c_status)
    }
}

impl<I: I2c> IoExpander for Pcf8574<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Pcf8574::set_pin_direction(self, pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        Pcf8574::set_port_direction(self, output_mask as u8)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        Pcf8574::write_pin(self, pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        Pcf8574::read_pin(self, pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        Pcf8574::write_port(self, mask as u8)
    }

    fn read_port(&mut self) -> Result<u16> {
        Ok(u16::from(Pcf8574::read_port(self)?))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Pcf8574<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, output_mask: u8, initial_outputs: u8) -> Result<()> {
        let wire = compute_wire_byte(output_mask, initial_outputs);
        self.write_wire_async(wire).await?;
        self.output_mask = output_mask;
        self.output_levels = initial_outputs;
        Ok(())
    }

    /// Async twin of [`set_pin_direction`](Self::set_pin_direction).
    pub async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next_mask = match dir {
            PinDirection::Output => self.output_mask | bit,
            PinDirection::Input => self.output_mask & !bit,
        };
        let wire = compute_wire_byte(next_mask, self.output_levels);
        self.write_wire_async(wire).await?;
        self.output_mask = next_mask;
        Ok(())
    }

    /// Async twin of [`set_port_direction`](Self::set_port_direction).
    pub async fn set_port_direction_async(&mut self, output_mask: u8) -> Result<()> {
        let wire = compute_wire_byte(output_mask, self.output_levels);
        self.write_wire_async(wire).await?;
        self.output_mask = output_mask;
        Ok(())
    }

    /// Async twin of [`write_pin`](Self::write_pin).
    pub async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        let bit = Self::validate_pin(pin)?;
        let next_levels = if high {
            self.output_levels | bit
        } else {
            self.output_levels & !bit
        };
        let wire = compute_wire_byte(self.output_mask, next_levels);
        self.write_wire_async(wire).await?;
        self.output_levels = next_levels;
        Ok(())
    }

    /// Async twin of [`write_port`](Self::write_port).
    pub async fn write_port_async(&mut self, levels: u8) -> Result<()> {
        let wire = compute_wire_byte(self.output_mask, levels);
        self.write_wire_async(wire).await?;
        self.output_levels = levels;
        Ok(())
    }

    /// Async twin of [`write_masked`](Self::write_masked).
    pub async fn write_masked_async(&mut self, mask: u8, values: u8) -> Result<()> {
        let next_levels = (self.output_levels & !mask) | (values & mask);
        let wire = compute_wire_byte(self.output_mask, next_levels);
        self.write_wire_async(wire).await?;
        self.output_levels = next_levels;
        Ok(())
    }

    /// Async twin of [`read_port`](Self::read_port).
    pub async fn read_port_async(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .read(self.address, &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`read_pin`](Self::read_pin).
    pub async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        let bit = Self::validate_pin(pin)?;
        let port = self.read_port_async().await?;
        Ok((port & bit) != 0)
    }

    /// Async twin of [`read_masked`](Self::read_masked).
    pub async fn read_masked_async(&mut self, mask: u8) -> Result<u8> {
        Ok(self.read_port_async().await? & mask)
    }

    /// Async twin of [`write_raw`](Self::write_raw).
    pub async fn write_raw_async(&mut self, byte: u8) -> Result<()> {
        self.write_wire_async(byte).await?;
        self.output_levels = byte;
        Ok(())
    }

    async fn write_wire_async(&mut self, byte: u8) -> Result<()> {
        self.bus
            .write(self.address, &[byte])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncIoExpander for Pcf8574<I> {
    fn pin_count(&self) -> u8 {
        PIN_COUNT
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        Pcf8574::set_pin_direction_async(self, pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        Pcf8574::set_port_direction_async(self, output_mask as u8).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        Pcf8574::write_pin_async(self, pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        Pcf8574::read_pin_async(self, pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        Pcf8574::write_port_async(self, mask as u8).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        Ok(u16::from(Pcf8574::read_port_async(self).await?))
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_address_ranges_and_variants() {
        for addr in BASE_ADDRESS..=MAX_ADDRESS {
            assert!(is_valid_address(addr));
            assert_eq!(Variant::from_address(addr), Some(Variant::Pcf8574));
        }
        for addr in ALT_BASE_ADDRESS..=ALT_MAX_ADDRESS {
            assert!(is_valid_address(addr));
            assert_eq!(Variant::from_address(addr), Some(Variant::Pcf8574A));
        }
        for bad in [0x00, 0x1F, 0x28, 0x37, 0x40, 0x7F, 0xFF] {
            assert!(!is_valid_address(bad));
            assert_eq!(Variant::from_address(bad), None);
        }
    }

    #[test]
    fn computes_wire_byte_preserving_inputs_high() {
        const ALL_INPUTS: u8 = compute_wire_byte(0x00, 0x00);
        const LOW_NIBBLE_OUT_LOW: u8 = compute_wire_byte(0x0F, 0x00);
        const MIXED: u8 = compute_wire_byte(0x3C, 0x14);
        const ALL_OUTPUTS_LOW: u8 = compute_wire_byte(0xFF, 0x00);

        assert_eq!(ALL_INPUTS, 0xFF);
        assert_eq!(LOW_NIBBLE_OUT_LOW, 0xF0);
        assert_eq!(MIXED, 0xD7);
        assert_eq!(ALL_OUTPUTS_LOW, 0x00);
    }
}
