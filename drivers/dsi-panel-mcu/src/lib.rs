//! Generic, board-agnostic I2C MIPI-DSI panel controller MCU driver (default 7-bit address
//! `0x45`) over `embedded-hal` (and opt-in `embedded-hal-async` under `feature = "async"`).
//!
//! Status: `untested on board`.
//!
//! Many modular MIPI-DSI touch display assemblies (4.3", 7", 8", 10.1" class panels) include an
//! onboard housekeeping microcontroller at I2C address `0x45` that sequences panel/touch resets,
//! rail enable, and PWM backlight brightness before the host sends MIPI-DSI DCS commands.
//!
//! Provenance: register addresses and command sequences (`0x95` reset/enable `[0x11]` -> delay ->
//! `[0x17]`, `0x96` PWM brightness `0..=255`, `0xAD` power control `0x00`/`0x01`/`0x02`, and the
//! legacy inverted-backlight sequence `0xC0`/`0xC2`/`0xAC`/`0xAB`/`0xAA`) are transcribed from
//! the open-source Linux DRM panel driver (`drivers/gpu/drm/panel/panel-waveshare-dsi.c`, Linux
//! 6.12 branch) and open-source DSI panel controller documentation.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_backlight::AsyncBacklightControl;
pub use lemnos_contract_backlight::BacklightControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the DSI panel controller MCU.
pub const DEFAULT_ADDRESS: u8 = 0x45;

/// Default reset settle delay in milliseconds between asserting (`0x11`) and releasing (`0x17`)
/// panel reset in [`reg::RESET_CTRL`] (`0x95`).
pub const DEFAULT_RESET_DELAY_MS: u32 = 20;

/// Register values for [`reg::RESET_CTRL`] (`0x95`).
pub const RESET_ASSERT: u8 = 0x11;
pub const RESET_RELEASE: u8 = 0x17;

/// 8-bit register addresses on the I2C `0x45` DSI panel controller MCU.
pub mod reg {
    /// Panel/touch reset and rail enable sequence register (`0x11` -> delay -> `0x17`).
    pub const RESET_CTRL: u8 = 0x95;
    /// Direct PWM backlight brightness register (`0` = off, `255` = full brightness).
    pub const BACKLIGHT_PWM: u8 = 0x96;
    /// Legacy backlight commit register (`0x01` latches [`LEGACY_BACKLIGHT`]).
    pub const LEGACY_COMMIT: u8 = 0xAA;
    /// Legacy inverted backlight register (`255 - brightness`).
    pub const LEGACY_BACKLIGHT: u8 = 0xAB;
    /// Legacy init register 2 (`0x01`).
    pub const LEGACY_INIT_2: u8 = 0xAC;
    /// Panel display power control (`0x00` = off, `0x01` = on, `0x02` = alternate 2-lane mode).
    pub const POWER_CTRL: u8 = 0xAD;
    /// Legacy init register 0 (`0x01`).
    pub const LEGACY_INIT_0: u8 = 0xC0;
    /// Legacy init register 1 (`0x01`).
    pub const LEGACY_INIT_1: u8 = 0xC2;
}

/// Register protocol variant spoken by the `0x45` panel controller MCU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Protocol {
    /// Standard `0x95` reset sequence (`0x11` -> delay -> `0x17`), direct `0x96` PWM brightness
    /// (`0..=255`), and `0xAD` power control.
    #[default]
    Standard,
    /// Legacy upstream Linux `panel-waveshare-dsi.c` sequence (`0xC0`/`0xC2`/`0xAC` init,
    /// inverted `0xAB` + commit `0xAA` backlight, `0xAD` power control).
    LegacyInverted,
}

/// Display power mode written to [`reg::POWER_CTRL`] (`0xAD`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum PowerMode {
    /// Panel display off (`0x00`).
    Off = 0x00,
    /// Panel display on (`0x01`, standard mode).
    On = 0x01,
    /// Alternate panel mode (`0x02`, used by 2-lane 1080p bridge variants).
    Alternate = 0x02,
}

/// Generic I2C `0x45` MIPI-DSI panel controller MCU driver.
#[derive(Debug)]
pub struct DsiPanelMcu<I> {
    bus: I,
    address: u8,
    protocol: Protocol,
    brightness: u8,
}

impl<I> DsiPanelMcu<I> {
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
            protocol: Protocol::Standard,
            brightness: 0,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x45`) using [`Protocol::Standard`].
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            protocol: Protocol::Standard,
            brightness: 0,
        }
    }

    /// Selects the MCU register [`Protocol`] variant.
    pub const fn with_protocol(mut self, protocol: Protocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// The configured register protocol variant.
    pub const fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// Last brightness value written via [`set_brightness`](Self::set_brightness).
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
}

impl<I: I2c> DsiPanelMcu<I> {
    /// Runs the panel controller reset/enable sequence with [`DEFAULT_RESET_DELAY_MS`] (20 ms).
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.init_with_delay_ms(delay, DEFAULT_RESET_DELAY_MS)
    }

    /// Runs the panel controller reset/enable sequence with a custom `reset_delay_ms` settle time.
    ///
    /// - [`Protocol::Standard`]: writes `(0x95, 0x11)`, waits `reset_delay_ms`, writes `(0x95, 0x17)`.
    /// - [`Protocol::LegacyInverted`]: writes `(0xC0, 0x01)`, `(0xC2, 0x01)`, `(0xAC, 0x01)`.
    pub fn init_with_delay_ms<D: DelayNs>(
        &mut self,
        delay: &mut D,
        reset_delay_ms: u32,
    ) -> Result<()> {
        match self.protocol {
            Protocol::Standard => {
                self.write_reg(reg::RESET_CTRL, RESET_ASSERT)?;
                delay.delay_ms(reset_delay_ms);
                self.write_reg(reg::RESET_CTRL, RESET_RELEASE)
            }
            Protocol::LegacyInverted => {
                self.write_reg(reg::LEGACY_INIT_0, 0x01)?;
                self.write_reg(reg::LEGACY_INIT_1, 0x01)?;
                self.write_reg(reg::LEGACY_INIT_2, 0x01)
            }
        }
    }

    /// Sets PWM backlight brightness (`0` = off, `255` = full).
    pub fn set_brightness(&mut self, level: u8) -> Result<()> {
        match self.protocol {
            Protocol::Standard => {
                self.write_reg(reg::BACKLIGHT_PWM, level)?;
            }
            Protocol::LegacyInverted => {
                self.write_reg(reg::LEGACY_BACKLIGHT, u8::MAX - level)?;
                self.write_reg(reg::LEGACY_COMMIT, 0x01)?;
            }
        }
        self.brightness = level;
        Ok(())
    }

    /// Sets panel power state in [`reg::POWER_CTRL`] (`0xAD`).
    pub fn set_power(&mut self, mode: PowerMode) -> Result<()> {
        self.write_reg(reg::POWER_CTRL, mode as u8)
    }

    /// Enables panel power (`0xAD = 0x01`).
    pub fn power_on(&mut self) -> Result<()> {
        self.set_power(PowerMode::On)
    }

    /// Disables panel power (`0xAD = 0x00`).
    pub fn power_off(&mut self) -> Result<()> {
        self.set_power(PowerMode::Off)
    }

    /// Writes one 8-bit register on the panel controller MCU.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> BacklightControl for DsiPanelMcu<I> {
    fn set_brightness(&mut self, level: u8) -> Result<()> {
        DsiPanelMcu::set_brightness(self, level)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> DsiPanelMcu<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.init_with_delay_ms_async(delay, DEFAULT_RESET_DELAY_MS)
            .await
    }

    /// Async twin of [`init_with_delay_ms`](Self::init_with_delay_ms).
    pub async fn init_with_delay_ms_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
        reset_delay_ms: u32,
    ) -> Result<()> {
        match self.protocol {
            Protocol::Standard => {
                self.write_reg_async(reg::RESET_CTRL, RESET_ASSERT).await?;
                delay.delay_ms(reset_delay_ms).await;
                self.write_reg_async(reg::RESET_CTRL, RESET_RELEASE).await
            }
            Protocol::LegacyInverted => {
                self.write_reg_async(reg::LEGACY_INIT_0, 0x01).await?;
                self.write_reg_async(reg::LEGACY_INIT_1, 0x01).await?;
                self.write_reg_async(reg::LEGACY_INIT_2, 0x01).await
            }
        }
    }

    /// Async twin of [`set_brightness`](Self::set_brightness).
    pub async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        match self.protocol {
            Protocol::Standard => {
                self.write_reg_async(reg::BACKLIGHT_PWM, level).await?;
            }
            Protocol::LegacyInverted => {
                self.write_reg_async(reg::LEGACY_BACKLIGHT, u8::MAX - level)
                    .await?;
                self.write_reg_async(reg::LEGACY_COMMIT, 0x01).await?;
            }
        }
        self.brightness = level;
        Ok(())
    }

    /// Async twin of [`set_power`](Self::set_power).
    pub async fn set_power_async(&mut self, mode: PowerMode) -> Result<()> {
        self.write_reg_async(reg::POWER_CTRL, mode as u8).await
    }

    /// Async twin of [`power_on`](Self::power_on).
    pub async fn power_on_async(&mut self) -> Result<()> {
        self.set_power_async(PowerMode::On).await
    }

    /// Async twin of [`power_off`](Self::power_off).
    pub async fn power_off_async(&mut self) -> Result<()> {
        self.set_power_async(PowerMode::Off).await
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBacklightControl for DsiPanelMcu<I> {
    async fn set_brightness_async(&mut self, level: u8) -> Result<()> {
        DsiPanelMcu::set_brightness_async(self, level).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}
