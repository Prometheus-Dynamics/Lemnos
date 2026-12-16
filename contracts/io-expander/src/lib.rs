//! Generic zero-allocation `#![no_std]` I/O expander contract for 8-bit and 16-bit I2C/SPI
//! GPIO expanders.
//!
//! [`IoExpander`] (and its opt-in `feature = "async"` [`AsyncIoExpander`] twin) lets bare-metal
//! board bring-up code drive LCD/touch reset lines, chip-selects, power enables, and status
//! inputs polymorphically across expanders (`ch32v003-exio`, `tca9554`, etc.) without heap
//! allocation.
//!
//! Direction convention: in [`IoExpander::set_port_direction`], bit `n = 1` selects output and
//! bit `n = 0` selects input; each driver translates to its chip's native polarity (for example
//! inverting for TI TCA9554 `CONFIGURATION`).

#![no_std]

pub use lemnos_core::{Result, Status};

/// Direction of an individual GPIO expander pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinDirection {
    /// Digital input.
    Input,
    /// Digital output.
    Output,
}

/// Generic zero-allocation synchronous GPIO expander trait (up to 16 pins).
pub trait IoExpander {
    /// Number of GPIO pins exposed by this expander (`1..=16`, typically `8` or `16`).
    fn pin_count(&self) -> u8;

    /// Configures a single `pin` (`0..pin_count()`) as input or output.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `pin >= pin_count()`.
    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()>;

    /// Configures all pins at once (`bit n = 1` selects output, `bit n = 0` selects input; bits
    /// `>= pin_count()` are ignored).
    fn set_port_direction(&mut self, output_mask: u16) -> Result<()>;

    /// Drives output `pin` (`0..pin_count()`) high (`true`) or low (`false`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `pin >= pin_count()`.
    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()>;

    /// Samples digital input `pin` (`0..pin_count()`), returning `true` when high.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `pin >= pin_count()`.
    fn read_pin(&mut self, pin: u8) -> Result<bool>;

    /// Writes the output port bitmask (lowest `pin_count()` bits; higher bits are ignored).
    fn write_port(&mut self, mask: u16) -> Result<()>;

    /// Reads the sampled input port bitmask (lowest `pin_count()` bits; higher bits are `0`).
    fn read_port(&mut self) -> Result<u16>;
}

impl<E: IoExpander + ?Sized> IoExpander for &mut E {
    fn pin_count(&self) -> u8 {
        (**self).pin_count()
    }

    fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        (**self).set_pin_direction(pin, dir)
    }

    fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
        (**self).set_port_direction(output_mask)
    }

    fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
        (**self).write_pin(pin, high)
    }

    fn read_pin(&mut self, pin: u8) -> Result<bool> {
        (**self).read_pin(pin)
    }

    fn write_port(&mut self, mask: u16) -> Result<()> {
        (**self).write_port(mask)
    }

    fn read_port(&mut self) -> Result<u16> {
        (**self).read_port()
    }
}

/// Async twin of [`IoExpander`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncIoExpander {
    /// Number of GPIO pins exposed by this expander (`1..=16`, typically `8` or `16`).
    fn pin_count(&self) -> u8;

    /// Async counterpart to [`IoExpander::set_pin_direction`].
    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()>;

    /// Async counterpart to [`IoExpander::set_port_direction`].
    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()>;

    /// Async counterpart to [`IoExpander::write_pin`].
    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()>;

    /// Async counterpart to [`IoExpander::read_pin`].
    async fn read_pin_async(&mut self, pin: u8) -> Result<bool>;

    /// Async counterpart to [`IoExpander::write_port`].
    async fn write_port_async(&mut self, mask: u16) -> Result<()>;

    /// Async counterpart to [`IoExpander::read_port`].
    async fn read_port_async(&mut self) -> Result<u16>;
}

#[cfg(feature = "async")]
impl<E: AsyncIoExpander + ?Sized> AsyncIoExpander for &mut E {
    fn pin_count(&self) -> u8 {
        (**self).pin_count()
    }

    async fn set_pin_direction_async(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
        (**self).set_pin_direction_async(pin, dir).await
    }

    async fn set_port_direction_async(&mut self, output_mask: u16) -> Result<()> {
        (**self).set_port_direction_async(output_mask).await
    }

    async fn write_pin_async(&mut self, pin: u8, high: bool) -> Result<()> {
        (**self).write_pin_async(pin, high).await
    }

    async fn read_pin_async(&mut self, pin: u8) -> Result<bool> {
        (**self).read_pin_async(pin).await
    }

    async fn write_port_async(&mut self, mask: u16) -> Result<()> {
        (**self).write_port_async(mask).await
    }

    async fn read_port_async(&mut self) -> Result<u16> {
        (**self).read_port_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dummy8 {
        dir: u8,
        out: u8,
        inp: u8,
    }

    impl IoExpander for Dummy8 {
        fn pin_count(&self) -> u8 {
            8
        }
        fn set_pin_direction(&mut self, pin: u8, dir: PinDirection) -> Result<()> {
            if pin >= 8 {
                return Err(Status::INVALID_ARGUMENT);
            }
            match dir {
                PinDirection::Output => self.dir |= 1 << pin,
                PinDirection::Input => self.dir &= !(1 << pin),
            }
            Ok(())
        }
        fn set_port_direction(&mut self, output_mask: u16) -> Result<()> {
            self.dir = output_mask as u8;
            Ok(())
        }
        fn write_pin(&mut self, pin: u8, high: bool) -> Result<()> {
            if pin >= 8 {
                return Err(Status::INVALID_ARGUMENT);
            }
            if high {
                self.out |= 1 << pin;
            } else {
                self.out &= !(1 << pin);
            }
            Ok(())
        }
        fn read_pin(&mut self, pin: u8) -> Result<bool> {
            if pin >= 8 {
                return Err(Status::INVALID_ARGUMENT);
            }
            Ok(self.inp & (1 << pin) != 0)
        }
        fn write_port(&mut self, mask: u16) -> Result<()> {
            self.out = mask as u8;
            Ok(())
        }
        fn read_port(&mut self) -> Result<u16> {
            Ok(u16::from(self.inp))
        }
    }

    #[test]
    fn blanket_mut_ref_forwards_io_expander() {
        let mut dev = Dummy8 {
            dir: 0,
            out: 0,
            inp: 0b1010_0001,
        };
        let r: &mut dyn IoExpander = &mut dev;
        assert_eq!(r.pin_count(), 8);
        r.set_port_direction(0x0F).unwrap();
        r.write_pin(2, true).unwrap();
        assert_eq!(r.read_pin(0), Ok(true));
        assert_eq!(r.read_port(), Ok(0b1010_0001));
    }
}
