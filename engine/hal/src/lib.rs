//! The hardware vocabulary of Lemnos, without `std` or allocation.
//!
//! - Bus traits come from [embedded-hal] 1.0 and [embedded-hal-async] 1.0,
//!   re-exported here ([`i2c`], [`spi`], [`digital`], [`delay`], [`pwm`],
//!   [`asynch`]). Lemnos device drivers are written against them, so they run
//!   on Linux and on microcontrollers alike.
//! - [`register`] adds register maps over I2C and SPI (blocking and async);
//!   [`asynch::Blocking`] runs async driver code over blocking buses and maps.
//! - [`power`] adds regulators and clock outputs.
//! - [`command_bus`] adds a command/data serial bus trait and its 4-wire SPI + D/C adapter.
//! - [`dsi`] adds a MIPI-DSI DCS command write and BTA read trait.
//! - [`mdio`] adds an IEEE 802.3 Clause 22 MDIO / SMI register bus trait.
//! - [`blocks`] adds what a driver asks of a hardware block (registers,
//!   interrupts, DMA, clocks, resets), a frame stream, and USB in both roles.
//! - [`usb_descriptors`] defines and checks the descriptor set a USB function presents.
//! - [`usb_match`] reads the board names that say what a USB device is: its vendor and product,
//!   or its class codes.
//! - [`raw`] defines claimed GPIO lines and PWM channels ([`raw::RawLine`],
//!   [`raw::RawPwm`]) and per-transfer SPI settings, for every layer.
//! - [`ErrorKind`] and [`HalError`] classify failures portably; [`erased`]
//!   reduces a bus's errors to `ErrorKind` so buses of different types fit
//!   one `dyn` bus.
//! - `mock` (feature `mock`) provides in-memory doubles for tests, one for each
//!   trait here.
//!
//! [embedded-hal]: https://docs.rs/embedded-hal
//! [embedded-hal-async]: https://docs.rs/embedded-hal-async

#![no_std]
#![forbid(unsafe_code)]

mod blocking;
pub mod blocks;
pub mod command_bus;
pub mod dsi;
pub mod erased;
mod error;
pub mod mdio;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
pub mod pio;
pub mod power;
pub mod raw;
pub mod register;
pub mod usb_descriptors;
pub mod usb_match;

pub use blocks::{
    Clocks, DmaBuffers, Interrupt, Lend, LendSource, LentBuffer, MAX_LEND_SOURCES, NetCounters,
    Parity, Registers, Reset, StartState, StopBits, StreamEndpoint, StreamStart, TookUp, Uart,
    UartFormat, UsbDevice, UsbFunction, UsbHost,
};
#[cfg(feature = "async")]
pub use command_bus::{AsyncCommandBus, AsyncSpiCommandBus};
pub use command_bus::{
    CommandBus, Spi3WireCommandBus, Spi3WireError, SpiCommandBus, SpiCommandError,
};
#[cfg(feature = "async")]
pub use dsi::AsyncDsiCommandBus;
pub use dsi::DsiCommandBus;
pub use embedded_hal;
pub use embedded_hal::{delay, digital, i2c, pwm, spi};
pub use embedded_hal_async;
pub use error::{ErrorKind, HalError};
#[cfg(feature = "async")]
pub use mdio::AsyncMdioBus;
pub use mdio::MdioBus;
pub use power::{ClockOutput, FixedClock, GpioRegulator, Regulator};
pub use register::{
    AddressWidth, Endian, I2cRegisters, RegWrite, RegisterBus, RegisterError, SpiRegisters,
};

/// The async bus traits ([`embedded_hal_async`]), and [`Blocking`](asynch::Blocking)
/// to use a blocking implementation through them.
pub mod asynch {
    pub use crate::blocking::Blocking;
    #[cfg(feature = "async")]
    pub use crate::command_bus::{AsyncCommandBus as CommandBus, AsyncSpiCommandBus};
    #[cfg(feature = "async")]
    pub use crate::dsi::AsyncDsiCommandBus as DsiCommandBus;
    #[cfg(feature = "async")]
    pub use crate::mdio::AsyncMdioBus as MdioBus;
    pub use crate::register::asynch::RegisterBus;
    pub use embedded_hal_async::{delay, digital, i2c, spi};
}
