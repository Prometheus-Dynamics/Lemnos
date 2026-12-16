//! Generic, board-agnostic Ilitek ILI9881C MIPI-DSI panel initialization driver.
//!
//! Status: `untested on board`.
//!
//! The driver speaks MIPI-DSI Display Command Set (DCS) packets over any
//! [`lemnos_hal::DsiCommandBus`] (and [`lemnos_hal::AsyncDsiCommandBus`] under
//! `feature = "async"`). It carries no board- or glass-specific vendor register table: the caller
//! passes its glass's `&[InitCmd<'_>]` sequence to [`Ili9881c::init`]. Reset GPIO ownership,
//! DSI PHY lane timing, video-mode scanout, and backlight control stay in the board crate.
//!
//! Standard DCS opcodes (`0x01`, `0x04`, `0x0A`, `0x10`, `0x11`, `0x20`, `0x21`, `0x28`, `0x29`,
//! `0x34`, `0x35`, `0x36`, `0x3A`), extended page-select packet (`0xFF [0x98, 0x81, page]`),
//! and reset/sleep/display-on delays follow the Ilitek ILI9881C datasheet, MIPI DCS
//! specification, and Linux v6.12 `drivers/gpu/drm/panel/panel-ilitek-ili9881c.c`.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::{Error as DigitalError, OutputPin};
use lemnos_hal::{DsiCommandBus, ErrorKind, HalError};

pub use lemnos_contract_display::{
    DisplayBusKind, DisplayTimingError, DisplayTimingInfo, DisplayTimingMetrics,
    DisplayTimingProfile, PanelBusValidator,
};
pub use lemnos_core::{Result, Status};

/// Fixed 2-byte prefix of the ILI9881C page-switch command (`0xFF [0x98, 0x81, page]`).
pub const PAGE_MAGIC: [u8; 2] = [0x98, 0x81];

/// Default MIPI-DSI timing profile (720x1280 ~60 Hz RGB888 at 64.627 MHz pixel clock).
pub const DEFAULT_TIMING: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::MipiDsi,
    720,
    1280,
    40,
    40,
    20,
    16,
    16,
    4,
    64_627,
    24,
);

/// Reset timing constants (milliseconds), per ILI9881C datasheet and Linux
/// `panel-ilitek-ili9881c.c`.
const RESET_PRE_HIGH_MS: u32 = 5;
const RESET_LOW_MS: u32 = 20;
const RESET_POST_HIGH_MS: u32 = 120;

/// Standard MIPI DCS software-reset, sleep, and display-on settle delays (milliseconds).
const SWRESET_DELAY_MS: u32 = 120;
const SLEEP_DELAY_MS: u32 = 120;
const DISPON_DELAY_MS: u32 = 20;

/// Ilitek ILI9881C and MIPI DCS command opcodes.
pub mod cmd {
    /// Software reset (120 ms settle).
    pub const SWRESET: u8 = 0x01;
    /// Read Display Identification Information (3 bytes).
    pub const RDDID: u8 = 0x04;
    /// Read Display Power Mode (1 byte; `0x9C` = booster on, sleep out, normal, display on).
    pub const RDDPM: u8 = 0x0A;
    /// Enter sleep mode (120 ms settle).
    pub const SLPIN: u8 = 0x10;
    /// Exit sleep mode (120 ms settle).
    pub const SLPOUT: u8 = 0x11;
    /// Display inversion off.
    pub const INVOFF: u8 = 0x20;
    /// Display inversion on.
    pub const INVON: u8 = 0x21;
    /// Display off.
    pub const DISPOFF: u8 = 0x28;
    /// Display on (20 ms settle).
    pub const DISPON: u8 = 0x29;
    /// Tearing effect line off.
    pub const TEOFF: u8 = 0x34;
    /// Tearing effect line on (1 parameter: `0x00` = V-blank, `0x01` = V+H-blank).
    pub const TEON: u8 = 0x35;
    /// Memory data access control (scan direction / RGB-BGR order).
    pub const MADCTL: u8 = 0x36;
    /// Interface pixel format (`0x55` = RGB565, `0x66` = RGB666, `0x77` = RGB888).
    pub const COLMOD: u8 = 0x3A;
    /// Extended command page select (`[0x98, 0x81, page]`).
    pub const SWITCH_PAGE: u8 = 0xFF;
}

/// Builds the 3-byte `SWITCH_PAGE` (`0xFF`) parameter array `[0x98, 0x81, page]`.
pub const fn page_switch_params(page: u8) -> [u8; 3] {
    [PAGE_MAGIC[0], PAGE_MAGIC[1], page]
}

/// One caller-supplied glass initialization DCS write and optional post-command delay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitCmd<'a> {
    /// 8-bit DCS command opcode.
    pub cmd: u8,
    /// Parameter bytes (0 bytes = DCS short write 0, 1 byte = short write 1, 2+ = long write).
    pub params: &'a [u8],
    /// Milliseconds to wait after sending this command (`0` = no delay).
    pub delay_ms: u16,
}

impl<'a> InitCmd<'a> {
    /// A DCS write with no post-command delay.
    pub const fn new(cmd: u8, params: &'a [u8]) -> Self {
        Self {
            cmd,
            params,
            delay_ms: 0,
        }
    }

    /// A DCS write followed by a `delay_ms` millisecond pause.
    pub const fn with_delay(cmd: u8, params: &'a [u8], delay_ms: u16) -> Self {
        Self {
            cmd,
            params,
            delay_ms,
        }
    }
}

/// Interface pixel format written to DCS `COLMOD` (`0x3A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum ColorFormat {
    /// 16-bit RGB565 (`COLMOD = 0x55`).
    Rgb565 = 0x55,
    /// 18-bit RGB666 (`COLMOD = 0x66`).
    Rgb666 = 0x66,
    /// 24-bit RGB888 (`COLMOD = 0x77`).
    #[default]
    Rgb888 = 0x77,
}

impl ColorFormat {
    /// Parameter byte written to `COLMOD` (`0x3A`).
    pub const fn colmod(self) -> u8 {
        self as u8
    }

    /// Bits per pixel for this interface format (`16`, `18`, or `24`).
    pub const fn bpp(self) -> u8 {
        match self {
            Self::Rgb565 => 16,
            Self::Rgb666 => 18,
            Self::Rgb888 => 24,
        }
    }
}

/// Decoded `RDDPM` (`0x0A`) Display Power Mode status byte (MIPI DCS section 6.4.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PowerMode(pub u8);

impl PowerMode {
    /// Bit 7: internal booster voltage is on.
    pub const fn booster_on(self) -> bool {
        (self.0 & (1 << 7)) != 0
    }

    /// Bit 6: idle mode is active.
    pub const fn idle_mode(self) -> bool {
        (self.0 & (1 << 6)) != 0
    }

    /// Bit 5: partial mode is active.
    pub const fn partial_mode(self) -> bool {
        (self.0 & (1 << 5)) != 0
    }

    /// Bit 4: controller is out of sleep mode.
    pub const fn sleep_out(self) -> bool {
        (self.0 & (1 << 4)) != 0
    }

    /// Bit 3: normal display mode is active.
    pub const fn normal_mode(self) -> bool {
        (self.0 & (1 << 3)) != 0
    }

    /// Bit 2: display output is enabled.
    pub const fn display_on(self) -> bool {
        (self.0 & (1 << 2)) != 0
    }

    /// Returns `true` when the panel reports booster on, sleep out, normal mode, and display on
    /// (`(raw & 0x9C) == 0x9C`).
    pub const fn is_active(self) -> bool {
        (self.0 & 0x9C) == 0x9C
    }
}

/// Panel configuration passed to [`Ili9881c::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PanelConfig {
    /// Interface pixel format written to `COLMOD` (`0x3A`).
    pub format: ColorFormat,
    /// Optional `MADCTL` (`0x36`) value applied on Page 0 after the glass table (`None` leaves
    /// it untouched).
    pub madctl: Option<u8>,
    /// Optional expected 3-byte `RDDID` (`0x04`) response verified over BTA before sending the
    /// glass table. Leave `None` on write-only DSI links or when glass OTP IDs vary.
    pub expected_id: Option<[u8; 3]>,
}

/// Ilitek ILI9881C MIPI-DSI panel controller driver.
#[derive(Debug)]
pub struct Ili9881c<B> {
    bus: B,
    config: PanelConfig,
    timing: DisplayTimingProfile,
}

impl<B> Ili9881c<B> {
    /// Creates a new driver wrapping `bus` with `config`. Does not touch the link yet.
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

    /// Borrows the underlying MIPI-DSI command bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying MIPI-DSI command bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying MIPI-DSI command bus.
    pub fn release(self) -> B {
        self.bus
    }

    /// Pulses the active-low panel reset pin (`high 5 ms -> low 20 ms -> high 120 ms`).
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

impl<B> DisplayTimingInfo for Ili9881c<B> {
    fn display_timing(&self) -> DisplayTimingProfile {
        self.timing
    }
}

impl<B: DsiCommandBus> Ili9881c<B> {
    /// Reads the 3-byte `RDDID` (`0x04`) identification response over BTA.
    pub fn read_id(&mut self) -> Result<[u8; 3]> {
        let mut id = [0u8; 3];
        self.dcs_read(cmd::RDDID, &mut id)?;
        Ok(id)
    }

    /// Verifies that the panel responds to `RDDID` (`0x04`) with `expected`. Returns
    /// `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self, expected: [u8; 3]) -> Result<()> {
        if self.read_id()? != expected {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Reads the 1-byte `RDDPM` (`0x0A`) Display Power Mode status register over BTA.
    pub fn read_power_mode(&mut self) -> Result<PowerMode> {
        let raw = self.bus.dcs_read_u8(cmd::RDDPM).map_err(dsi_status)?;
        Ok(PowerMode(raw))
    }

    /// Selects extended command `page` (`0xFF [0x98, 0x81, page]`).
    pub fn select_page(&mut self, page: u8) -> Result<()> {
        let params = page_switch_params(page);
        self.dcs_write(cmd::SWITCH_PAGE, &params)
    }

    /// Selects Page 0, issues `SWRESET` (`0x01`), and waits 120 ms for reset completion.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.select_page(0x00)?;
        self.dcs_write(cmd::SWRESET, &[])?;
        delay.delay_ms(SWRESET_DELAY_MS);
        Ok(())
    }

    /// Initializes the panel using a caller-supplied glass `table`:
    ///
    /// 1. When `config.expected_id` is `Some(expected)`, probes `RDDID` (`0x04`) and returns
    ///    `NO_DEVICE` before sending any writes if the ID does not match.
    /// 2. Replays every entry in `table` verbatim with its per-command delay (never stripping
    ///    parameter bytes by opcode, so non-zero page registers that share `0x11` / `0x29`
    ///    opcodes are sent as 1-parameter DCS writes rather than 0-parameter `SLPOUT` / `DISPON`).
    /// 3. Switches back to Page 0 (`0xFF [0x98, 0x81, 0x00]`).
    /// 4. Writes `COLMOD` (`0x3A`) and optional `MADCTL` (`0x36`).
    /// 5. Sends `SLPOUT` (`0x11`, 120 ms wait) and `DISPON` (`0x29`, 20 ms wait).
    pub fn init<D: DelayNs>(&mut self, table: &[InitCmd<'_>], delay: &mut D) -> Result<()> {
        if let Some(expected) = self.config.expected_id {
            self.probe(expected)?;
        }

        for entry in table {
            self.dcs_write(entry.cmd, entry.params)?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms));
            }
        }

        self.select_page(0x00)?;
        self.dcs_write(cmd::COLMOD, &[self.config.format.colmod()])?;
        if let Some(madctl) = self.config.madctl {
            self.dcs_write(cmd::MADCTL, &[madctl])?;
        }

        self.dcs_write(cmd::SLPOUT, &[])?;
        delay.delay_ms(SLEEP_DELAY_MS);
        self.dcs_write(cmd::DISPON, &[])?;
        delay.delay_ms(DISPON_DELAY_MS);
        Ok(())
    }

    /// Turns panel display output on (`DISPON`) or off (`DISPOFF`).
    pub fn set_display_on(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.dcs_write(opcode, &[])
    }

    /// Enters (`SLPIN`) or exits (`SLPOUT`) sleep mode and waits 120 ms.
    pub fn set_sleep<D: DelayNs>(&mut self, sleep: bool, delay: &mut D) -> Result<()> {
        let opcode = if sleep { cmd::SLPIN } else { cmd::SLPOUT };
        self.dcs_write(opcode, &[])?;
        delay.delay_ms(SLEEP_DELAY_MS);
        Ok(())
    }

    /// Enables (`INVON`) or disables (`INVOFF`) display color inversion.
    pub fn set_inversion(&mut self, inverted: bool) -> Result<()> {
        let opcode = if inverted { cmd::INVON } else { cmd::INVOFF };
        self.dcs_write(opcode, &[])
    }

    /// Enables tearing-effect output (`Some(mode)` -> `TEON`) or disables it (`None` -> `TEOFF`).
    pub fn set_tearing_effect(&mut self, mode: Option<u8>) -> Result<()> {
        match mode {
            Some(m) => self.dcs_write(cmd::TEON, &[m]),
            None => self.dcs_write(cmd::TEOFF, &[]),
        }
    }

    /// Writes `MADCTL` (`0x36`) memory access control on Page 0.
    pub fn set_madctl(&mut self, madctl: u8) -> Result<()> {
        self.dcs_write(cmd::MADCTL, &[madctl])
    }

    /// Writes `COLMOD` (`0x3A`) interface pixel format on Page 0 and updates the active timing
    /// depth.
    pub fn set_color_format(&mut self, format: ColorFormat) -> Result<()> {
        self.dcs_write(cmd::COLMOD, &[format.colmod()])?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
    }

    /// Writes `COLMOD` (`0x3A`) interface pixel format on Page 0 and updates the active timing
    /// depth (alias for [`set_color_format`](Self::set_color_format)).
    pub fn set_pixel_format(&mut self, format: ColorFormat) -> Result<()> {
        self.set_color_format(format)
    }

    /// Sends one raw DCS write packet.
    pub fn dcs_write(&mut self, command: u8, params: &[u8]) -> Result<()> {
        self.bus.dcs_write(command, params).map_err(dsi_status)
    }

    /// Performs one raw BTA DCS read packet.
    pub fn dcs_read(&mut self, command: u8, out: &mut [u8]) -> Result<()> {
        self.bus.dcs_read(command, out).map_err(dsi_status)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncDsiCommandBus> Ili9881c<B> {
    /// Async twin of [`read_id`](Self::read_id).
    pub async fn read_id_async(&mut self) -> Result<[u8; 3]> {
        let mut id = [0u8; 3];
        self.dcs_read_async(cmd::RDDID, &mut id).await?;
        Ok(id)
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self, expected: [u8; 3]) -> Result<()> {
        if self.read_id_async().await? != expected {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`read_power_mode`](Self::read_power_mode).
    pub async fn read_power_mode_async(&mut self) -> Result<PowerMode> {
        let raw = self.bus.dcs_read_u8(cmd::RDDPM).await.map_err(dsi_status)?;
        Ok(PowerMode(raw))
    }

    /// Async twin of [`select_page`](Self::select_page).
    pub async fn select_page_async(&mut self, page: u8) -> Result<()> {
        let params = page_switch_params(page);
        self.dcs_write_async(cmd::SWITCH_PAGE, &params).await
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.select_page_async(0x00).await?;
        self.dcs_write_async(cmd::SWRESET, &[]).await?;
        delay.delay_ms(SWRESET_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[InitCmd<'_>],
        delay: &mut D,
    ) -> Result<()> {
        if let Some(expected) = self.config.expected_id {
            self.probe_async(expected).await?;
        }

        for entry in table {
            self.dcs_write_async(entry.cmd, entry.params).await?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms)).await;
            }
        }

        self.select_page_async(0x00).await?;
        self.dcs_write_async(cmd::COLMOD, &[self.config.format.colmod()])
            .await?;
        if let Some(madctl) = self.config.madctl {
            self.dcs_write_async(cmd::MADCTL, &[madctl]).await?;
        }

        self.dcs_write_async(cmd::SLPOUT, &[]).await?;
        delay.delay_ms(SLEEP_DELAY_MS).await;
        self.dcs_write_async(cmd::DISPON, &[]).await?;
        delay.delay_ms(DISPON_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`set_display_on`](Self::set_display_on).
    pub async fn set_display_on_async(&mut self, on: bool) -> Result<()> {
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.dcs_write_async(opcode, &[]).await
    }

    /// Async twin of [`set_sleep`](Self::set_sleep).
    pub async fn set_sleep_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        sleep: bool,
        delay: &mut D,
    ) -> Result<()> {
        let opcode = if sleep { cmd::SLPIN } else { cmd::SLPOUT };
        self.dcs_write_async(opcode, &[]).await?;
        delay.delay_ms(SLEEP_DELAY_MS).await;
        Ok(())
    }

    /// Async twin of [`set_inversion`](Self::set_inversion).
    pub async fn set_inversion_async(&mut self, inverted: bool) -> Result<()> {
        let opcode = if inverted { cmd::INVON } else { cmd::INVOFF };
        self.dcs_write_async(opcode, &[]).await
    }

    /// Async twin of [`set_tearing_effect`](Self::set_tearing_effect).
    pub async fn set_tearing_effect_async(&mut self, mode: Option<u8>) -> Result<()> {
        match mode {
            Some(m) => self.dcs_write_async(cmd::TEON, &[m]).await,
            None => self.dcs_write_async(cmd::TEOFF, &[]).await,
        }
    }

    /// Async twin of [`set_madctl`](Self::set_madctl).
    pub async fn set_madctl_async(&mut self, madctl: u8) -> Result<()> {
        self.dcs_write_async(cmd::MADCTL, &[madctl]).await
    }

    /// Async twin of [`set_color_format`](Self::set_color_format).
    pub async fn set_color_format_async(&mut self, format: ColorFormat) -> Result<()> {
        self.dcs_write_async(cmd::COLMOD, &[format.colmod()])
            .await?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: ColorFormat) -> Result<()> {
        self.set_color_format_async(format).await
    }

    /// Async twin of [`dcs_write`](Self::dcs_write).
    pub async fn dcs_write_async(&mut self, command: u8, params: &[u8]) -> Result<()> {
        self.bus
            .dcs_write(command, params)
            .await
            .map_err(dsi_status)
    }

    /// Async twin of [`dcs_read`](Self::dcs_read).
    pub async fn dcs_read_async(&mut self, command: u8, out: &mut [u8]) -> Result<()> {
        self.bus.dcs_read(command, out).await.map_err(dsi_status)
    }
}

fn dsi_status<E: HalError>(err: E) -> Status {
    status_of(err.kind())
}

fn pin_status<E: DigitalError>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
