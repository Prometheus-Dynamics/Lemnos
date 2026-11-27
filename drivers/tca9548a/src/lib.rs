//! Generic, board-agnostic TI TCA9548A / NXP PCA9548A 8-channel I2C bus switch / multiplexer
//! driver over `embedded-hal` (and opt-in `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! The device sits at 7-bit I2C address `0x70..=0x77` (strapping pins `A2..A0`) and exposes a
//! single 8-bit channel-enable control byte: bit `n` (`0..=7`) connects downstream bus `SDn/SCn`
//! to the upstream bus. This lets one I2C controller address multiple downstream peripherals that
//! share a fixed I2C address (for example dual camera sensors).
//!
//! Address range (`0x70..=0x77`), single-byte control register protocol, and active-low reset
//! timing follow the Texas Instruments TCA9548A and NXP PCA9548A datasheets.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::i2c::{Error as I2cError, I2c};

pub use lemnos_core::{Result, Status};

/// Lowest 7-bit I2C address (`A2=0, A1=0, A0=0`).
pub const ADDR_BASE: u8 = 0x70;
/// Highest 7-bit I2C address (`A2=1, A1=1, A0=1`).
pub const ADDR_MAX: u8 = 0x77;
/// Default 7-bit I2C address ([`ADDR_BASE`] = `0x70`).
pub const DEFAULT_ADDRESS: u8 = ADDR_BASE;
/// Number of downstream I2C channels (`0..=7`).
pub const CHANNEL_COUNT: u8 = 8;

/// Conservative active-low reset pulse / recovery delay (microseconds; datasheet min is 6 ns).
const RESET_PULSE_US: u32 = 10;

/// Generic TI TCA9548A / NXP PCA9548A 8-channel I2C multiplexer driver.
#[derive(Debug)]
pub struct Tca9548a<I> {
    bus: I,
    address: u8,
    cached_mask: Option<u8>,
}

impl<I> Tca9548a<I> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x70..=0x77`) without touching the bus yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x70..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(ADDR_BASE..=ADDR_MAX).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            cached_mask: None,
        })
    }

    /// Creates a driver at the default address ([`DEFAULT_ADDRESS`] = `0x70`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            cached_mask: None,
        }
    }

    /// Configured 7-bit I2C address (`0x70..=0x77`).
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Last channel bitmask confirmed written to or read from the switch, if known.
    pub const fn cached_mask(&self) -> Option<u8> {
        self.cached_mask
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus (invalidates cached channel mask).
    pub fn bus_mut(&mut self) -> &mut I {
        self.cached_mask = None;
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> I {
        self.bus
    }

    /// Pulses the active-low `RESET` pin (10 us low -> 10 us high), disconnecting all channels.
    pub fn hard_reset<RST: OutputPin, D: DelayNs>(rst: &mut RST, delay: &mut D) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_us(RESET_PULSE_US);
        rst.set_high().map_err(pin_status)?;
        delay.delay_us(RESET_PULSE_US);
        Ok(())
    }

    /// Async twin of [`hard_reset`](Self::hard_reset).
    #[cfg(feature = "async")]
    pub async fn hard_reset_async<RST: OutputPin, D: lemnos_hal::asynch::delay::DelayNs>(
        rst: &mut RST,
        delay: &mut D,
    ) -> Result<()> {
        rst.set_low().map_err(pin_status)?;
        delay.delay_us(RESET_PULSE_US).await;
        rst.set_high().map_err(pin_status)?;
        delay.delay_us(RESET_PULSE_US).await;
        Ok(())
    }
}

impl<I: I2c> Tca9548a<I> {
    /// Connects a single downstream `channel` (`0..=7`) and disconnects all others.
    ///
    /// Returns `INVALID_ARGUMENT` if `channel >= 8`.
    pub fn select_channel(&mut self, channel: u8) -> Result<()> {
        if channel >= CHANNEL_COUNT {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.select_mask(1u8 << channel)
    }

    /// Writes the raw 8-bit downstream channel enable `mask` (bit `n` enables channel `n`).
    pub fn select_mask(&mut self, mask: u8) -> Result<()> {
        if let Err(err) = self.bus.write(self.address, &[mask]) {
            self.cached_mask = None;
            return Err(i2c_status(err));
        }
        self.cached_mask = Some(mask);
        Ok(())
    }

    /// Disconnects all 8 downstream channels (`mask = 0x00`).
    pub fn disable_all(&mut self) -> Result<()> {
        self.select_mask(0x00)
    }

    /// Reads the current 8-bit channel enable mask back from the switch.
    pub fn read_mask(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        if let Err(err) = self.bus.read(self.address, &mut buf) {
            self.cached_mask = None;
            return Err(i2c_status(err));
        }
        self.cached_mask = Some(buf[0]);
        Ok(buf[0])
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Tca9548a<I> {
    /// Async twin of [`select_channel`](Self::select_channel).
    pub async fn select_channel_async(&mut self, channel: u8) -> Result<()> {
        if channel >= CHANNEL_COUNT {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.select_mask_async(1u8 << channel).await
    }

    /// Async twin of [`select_mask`](Self::select_mask).
    pub async fn select_mask_async(&mut self, mask: u8) -> Result<()> {
        if let Err(err) = self.bus.write(self.address, &[mask]).await {
            self.cached_mask = None;
            return Err(i2c_status(err));
        }
        self.cached_mask = Some(mask);
        Ok(())
    }

    /// Async twin of [`disable_all`](Self::disable_all).
    pub async fn disable_all_async(&mut self) -> Result<()> {
        self.select_mask_async(0x00).await
    }

    /// Async twin of [`read_mask`](Self::read_mask).
    pub async fn read_mask_async(&mut self) -> Result<u8> {
        let mut buf = [0u8; 1];
        if let Err(err) = self.bus.read(self.address, &mut buf).await {
            self.cached_mask = None;
            return Err(i2c_status(err));
        }
        self.cached_mask = Some(buf[0]);
        Ok(buf[0])
    }
}

fn i2c_status<E: I2cError>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
