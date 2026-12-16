//! Generic, board-agnostic Sitronix ST7701S RGB-interface panel initialization driver.
//!
//! Status: `untested on board`.
//!
//! The driver sends initialization commands over any [`lemnos_hal::CommandBus`] — typically a
//! board-supplied 3-wire 9-bit SPI adapter (command bit `0`, parameter bit `1`), or a 4-wire
//! SPI + D/C adapter. It carries no board- or glass-specific vendor register table: the caller
//! passes its glass's `&[InitCmd<'_>]` sequence to [`St7701::init`]. Parallel RGB scanout
//! timing, reset/IO-expander pins, and backlight control stay in the board crate.
//!
//! Standard DCS opcodes (`0x01`, `0x10`, `0x11`, `0x20`, `0x21`, `0x22`, `0x23`, `0x28`, `0x29`,
//! `0x36`, `0x3A`), Command2 bank-select packet (`0xFF [0x77, 0x01, 0x00, 0x00, bank]`), RGB
//! interface `COLMOD` values (`0x50` / `0x60` / `0x70`), and reset/sleep delays follow the
//! Sitronix ST7701S datasheet, MIPI DCS specification, and Linux v6.12
//! `drivers/gpu/drm/panel/panel-sitronix-st7701.c`.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::{CommandBus, ErrorKind, HalError};

pub use lemnos_contract_display::{
    DisplayBusKind, DisplayTimingError, DisplayTimingInfo, DisplayTimingMetrics,
    DisplayTimingProfile, PanelBusValidator,
};
pub use lemnos_core::{Result, Status};

/// Default parallel RGB timing profile (480x480 ~60 Hz RGB565 at 16 MHz pixel clock).
pub const DEFAULT_TIMING: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::RgbParallel,
    480,
    480,
    20,
    20,
    10,
    12,
    12,
    4,
    16_000,
    16,
);

/// Reset timing constants (milliseconds), per ST7701S datasheet (`tRT <= 120 ms`).
const RESET_PRE_HIGH_MS: u32 = 1;
const RESET_LOW_MS: u32 = 10;
const RESET_POST_HIGH_MS: u32 = 120;

/// Software reset, sleep, and display-on settle delays (milliseconds).
const SWRESET_DELAY_MS: u32 = 120;
const SLEEP_DELAY_MS: u32 = 120;
const DISPON_DELAY_MS: u32 = 20;

/// Sitronix ST7701S and MIPI DCS command opcodes.
pub mod cmd {
    /// Software reset (120 ms settle).
    pub const SWRESET: u8 = 0x01;
    /// Enter sleep mode (120 ms settle).
    pub const SLPIN: u8 = 0x10;
    /// Exit sleep mode (120 ms settle).
    pub const SLPOUT: u8 = 0x11;
    /// Display inversion off.
    pub const INVOFF: u8 = 0x20;
    /// Display inversion on.
    pub const INVON: u8 = 0x21;
    /// All pixels off (panel test command).
    pub const ALLPOFF: u8 = 0x22;
    /// All pixels on (panel test command).
    pub const ALLPON: u8 = 0x23;
    /// Display off.
    pub const DISPOFF: u8 = 0x28;
    /// Display on (20 ms settle).
    pub const DISPON: u8 = 0x29;
    /// Memory data access control (scan direction / RGB-BGR order).
    pub const MADCTL: u8 = 0x36;
    /// Interface pixel format (`0x50` = RGB565, `0x60` = RGB666, `0x70` = RGB888).
    pub const COLMOD: u8 = 0x3A;
    /// Command2 bank select (`[0x77, 0x01, 0x00, 0x00, bank]`).
    pub const CMD2BKX_SEL: u8 = 0xFF;
}

/// ST7701S command page selected via `CMD2BKX_SEL` (`0xFF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum CommandBank {
    /// Command1 (standard DCS page; disables Command2).
    #[default]
    Command1 = 0x00,
    /// Command2 Bank 0 (panel resolution, porch, gamma, display control).
    Bk0 = 0x10,
    /// Command2 Bank 1 (power, VCOM, GIP timing).
    Bk1 = 0x11,
    /// Command2 Bank 3 (sunlight readability / extended controls).
    Bk3 = 0x13,
}

impl CommandBank {
    /// Returns the 5-byte `CMD2BKX_SEL` (`0xFF`) parameter sequence for this bank.
    pub const fn cmd2bkx_params(self) -> [u8; 5] {
        [0x77, 0x01, 0x00, 0x00, self as u8]
    }
}

/// One caller-supplied glass initialization command and optional post-command delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitCmd<'a> {
    /// 8-bit command byte.
    pub cmd: u8,
    /// Parameter bytes sent immediately after `cmd`.
    pub params: &'a [u8],
    /// Milliseconds to wait after sending this command (`0` = no delay).
    pub delay_ms: u16,
}

impl<'a> InitCmd<'a> {
    /// A command with no post-command delay.
    pub const fn new(cmd: u8, params: &'a [u8]) -> Self {
        Self {
            cmd,
            params,
            delay_ms: 0,
        }
    }

    /// A command followed by a `delay_ms` millisecond pause.
    pub const fn with_delay(cmd: u8, params: &'a [u8], delay_ms: u16) -> Self {
        Self {
            cmd,
            params,
            delay_ms,
        }
    }
}

/// Parallel RGB interface pixel format written to `COLMOD` (`0x3A`, `VIPF[2:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum RgbFormat {
    /// 16-bit RGB565 (`COLMOD = 0x50`).
    #[default]
    Rgb565 = 0x50,
    /// 18-bit RGB666 (`COLMOD = 0x60`).
    Rgb666 = 0x60,
    /// 24-bit RGB888 (`COLMOD = 0x70`).
    Rgb888 = 0x70,
}

impl RgbFormat {
    /// Parameter byte written to `COLMOD` (`0x3A`).
    pub const fn colmod(self) -> u8 {
        self as u8
    }

    /// Bits per pixel for this RGB interface format (`16`, `18`, or `24`).
    pub const fn bpp(self) -> u8 {
        match self {
            Self::Rgb565 => 16,
            Self::Rgb666 => 18,
            Self::Rgb888 => 24,
        }
    }
}

/// Panel configuration passed to [`St7701::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PanelConfig {
    /// Parallel RGB pixel format written to `COLMOD` (`0x3A`).
    pub format: RgbFormat,
    /// Whether to enable display inversion (`INVON` when `true`, `INVOFF` when `false`).
    pub invert: bool,
    /// Optional `MADCTL` (`0x36`) value applied on Command1 (`None` leaves glass setting alone).
    pub madctl: Option<u8>,
    /// Skip the leading `SWRESET` (`0x01` + 120 ms) when the caller already ran [`St7701::hard_reset`].
    pub skip_swreset: bool,
}

/// Sitronix ST7701S panel controller driver over any [`CommandBus`].
#[derive(Debug)]
pub struct St7701<B> {
    bus: B,
    config: PanelConfig,
    timing: DisplayTimingProfile,
}

impl<B> St7701<B> {
    /// Creates a new driver wrapping `bus` with `config`. Does not touch the bus yet.
    pub const fn new(bus: B, config: PanelConfig) -> Self {
        let mut timing = DEFAULT_TIMING;
        timing.bpp = config.format.bpp();
        Self {
            bus,
            config,
            timing,
        }
    }

    /// Overrides the [`DisplayTimingProfile`] reported by [`DisplayTimingInfo`].
    pub const fn with_timing(mut self, timing: DisplayTimingProfile) -> Self {
        self.timing = timing;
        self
    }

    /// Updates the [`DisplayTimingProfile`] reported by [`DisplayTimingInfo`].
    pub fn set_timing(&mut self, timing: DisplayTimingProfile) {
        self.timing = timing;
    }

    /// Returns the active panel configuration.
    pub const fn config(&self) -> PanelConfig {
        self.config
    }

    /// Borrows the underlying command bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying command bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying command bus.
    pub fn release(self) -> B {
        self.bus
    }

    /// Pulses the active-low panel reset pin (`high 1 ms -> low 10 ms -> high 120 ms`).
    pub fn hard_reset<RST: OutputPin, D: DelayNs>(rst: &mut RST, delay: &mut D) -> Result<()> {
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(RESET_PRE_HIGH_MS);
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(RESET_LOW_MS);
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(RESET_POST_HIGH_MS);
        Ok(())
    }

    /// Async twin of [`hard_reset`](Self::hard_reset).
    #[cfg(feature = "async")]
    pub async fn hard_reset_async<RST: OutputPin, D: lemnos_hal::asynch::delay::DelayNs>(
        rst: &mut RST,
        delay: &mut D,
    ) -> Result<()> {
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(RESET_PRE_HIGH_MS).await;
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(RESET_LOW_MS).await;
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(RESET_POST_HIGH_MS).await;
        Ok(())
    }
}

impl<B> DisplayTimingInfo for St7701<B> {
    fn display_timing(&self) -> DisplayTimingProfile {
        self.timing
    }
}

impl<B: CommandBus> St7701<B> {
    /// Selects Command1 or one of the Command2 banks (`0xFF [0x77, 0x01, 0x00, 0x00, bank]`).
    pub fn select_bank(&mut self, bank: CommandBank) -> Result<()> {
        let params = bank.cmd2bkx_params();
        self.write_command(cmd::CMD2BKX_SEL, &params)
    }

    /// Issues `SWRESET` (`0x01`) and waits 120 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_command(cmd::SWRESET, &[])?;
        delay.delay_ms(SWRESET_DELAY_MS);
        Ok(())
    }

    /// Initializes the panel using a caller-supplied glass `table`:
    ///
    /// 1. Unless `config.skip_swreset` is set, sends `SWRESET` (`0x01`) and waits 120 ms.
    /// 2. Replays every entry in `table` with its per-command delay.
    /// 3. Switches back to [`CommandBank::Command1`] (`0xFF [0x77, 0x01, 0x00, 0x00, 0x00]`).
    /// 4. Writes `COLMOD` (`0x3A`), optional `MADCTL` (`0x36`), and `INVON` / `INVOFF`.
    /// 5. Sends `SLPOUT` (`0x11`, 120 ms wait) and `DISPON` (`0x29`, 20 ms wait).
    pub fn init<D: DelayNs>(&mut self, table: &[InitCmd<'_>], delay: &mut D) -> Result<()> {
        if !self.config.skip_swreset {
            self.soft_reset(delay)?;
        }

        for entry in table {
            self.write_command(entry.cmd, entry.params)?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms));
            }
        }

        self.select_bank(CommandBank::Command1)?;
        self.write_command(cmd::COLMOD, &[self.config.format.colmod()])?;
        if let Some(madctl) = self.config.madctl {
            self.write_command(cmd::MADCTL, &[madctl])?;
        }
        self.set_inversion(self.config.invert)?;

        self.write_command(cmd::SLPOUT, &[])?;
        delay.delay_ms(SLEEP_DELAY_MS);
        self.write_command(cmd::DISPON, &[])?;
        delay.delay_ms(DISPON_DELAY_MS);
        Ok(())
    }

    /// Turns panel display output on (`DISPON`) or off (`DISPOFF`).
    pub fn set_display_on(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.write_command(opcode, &[])
    }

    /// Enters (`SLPIN`) or exits (`SLPOUT`) sleep mode and waits 120 ms.
    pub fn set_sleep<D: DelayNs>(&mut self, sleep: bool, delay: &mut D) -> Result<()> {
        let opcode = if sleep { cmd::SLPIN } else { cmd::SLPOUT };
        self.write_command(opcode, &[])?;
        delay.delay_ms(SLEEP_DELAY_MS);
        Ok(())
    }

    /// Enables (`INVON`) or disables (`INVOFF`) color inversion.
    pub fn set_inversion(&mut self, invert: bool) -> Result<()> {
        let opcode = if invert { cmd::INVON } else { cmd::INVOFF };
        self.write_command(opcode, &[])
    }

    /// Forces all pixels on (`ALLPON`) or off (`ALLPOFF`) for panel bring-up checks.
    pub fn set_all_pixels(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::ALLPON } else { cmd::ALLPOFF };
        self.write_command(opcode, &[])
    }

    /// Writes `COLMOD` (`0x3A`) to change the RGB pixel format and updates the active timing depth.
    pub fn set_pixel_format(&mut self, format: RgbFormat) -> Result<()> {
        self.write_command(cmd::COLMOD, &[format.colmod()])?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
    }

    /// Sends one raw command and its parameter bytes over the underlying [`CommandBus`].
    pub fn write_command(&mut self, command: u8, params: &[u8]) -> Result<()> {
        self.bus.write_command(command, params).map_err(bus_status)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncCommandBus> St7701<B> {
    /// Async twin of [`select_bank`](Self::select_bank).
    pub async fn select_bank_async(&mut self, bank: CommandBank) -> Result<()> {
        let params = bank.cmd2bkx_params();
        self.write_command_async(cmd::CMD2BKX_SEL, &params).await
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_command_async(cmd::SWRESET, &[]).await?;
        delay.delay_ms(SWRESET_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[InitCmd<'_>],
        delay: &mut D,
    ) -> Result<()> {
        if !self.config.skip_swreset {
            self.soft_reset_async(delay).await?;
        }

        for entry in table {
            self.write_command_async(entry.cmd, entry.params).await?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms)).await;
            }
        }

        self.select_bank_async(CommandBank::Command1).await?;
        self.write_command_async(cmd::COLMOD, &[self.config.format.colmod()])
            .await?;
        if let Some(madctl) = self.config.madctl {
            self.write_command_async(cmd::MADCTL, &[madctl]).await?;
        }
        self.set_inversion_async(self.config.invert).await?;

        self.write_command_async(cmd::SLPOUT, &[]).await?;
        delay.delay_ms(SLEEP_DELAY_MS).await;
        self.write_command_async(cmd::DISPON, &[]).await?;
        delay.delay_ms(DISPON_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`set_display_on`](Self::set_display_on).
    pub async fn set_display_on_async(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.write_command_async(opcode, &[]).await
    }

    /// Async twin of [`set_sleep`](Self::set_sleep).
    pub async fn set_sleep_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        sleep: bool,
        delay: &mut D,
    ) -> Result<()> {
        let opcode = if sleep { cmd::SLPIN } else { cmd::SLPOUT };
        self.write_command_async(opcode, &[]).await?;
        delay.delay_ms(SLEEP_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`set_inversion`](Self::set_inversion).
    pub async fn set_inversion_async(&mut self, invert: bool) -> Result<()> {
        let opcode = if invert { cmd::INVON } else { cmd::INVOFF };
        self.write_command_async(opcode, &[]).await
    }

    /// Async twin of [`set_all_pixels`](Self::set_all_pixels).
    pub async fn set_all_pixels_async(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::ALLPON } else { cmd::ALLPOFF };
        self.write_command_async(opcode, &[]).await
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: RgbFormat) -> Result<()> {
        self.write_command_async(cmd::COLMOD, &[format.colmod()])
            .await?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
    }

    /// Async twin of [`write_command`](Self::write_command).
    pub async fn write_command_async(&mut self, command: u8, params: &[u8]) -> Result<()> {
        self.bus
            .write_command(command, params)
            .await
            .map_err(bus_status)
    }
}

fn bus_status<E: HalError>(err: E) -> Status {
    status_of(err.kind())
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
