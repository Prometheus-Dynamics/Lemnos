//! Generic, board-agnostic Fitipower JD9365DA MIPI-DSI panel initialization driver.
//!
//! Status: `untested on board`.
//!
//! The driver speaks MIPI-DSI Display Command Set (DCS) packets over any
//! [`lemnos_hal::DsiCommandBus`]. It carries no board- or glass-specific vendor register table:
//! the caller passes its glass's `&[InitCmd<'_>]` sequence to [`Jd9365::init`]. Reset GPIO
//! ownership, DSI PHY lane timing, video-mode scanout, and backlight control stay in the board
//! crate.
//!
//! Standard DCS opcodes (`0x01`, `0x04`, `0x0A`, `0x10`, `0x11`, `0x28`, `0x29`, `0x34`, `0x35`,
//! `0x36`, `0x3A`), expected `RDDID` bytes (`[0x93, 0x65, 0x04]`), Page 0 password unlock
//! (`0xE0 = 0x00`, `0xE1 = 0x93`, `0xE2 = 0x65`, `0xE3 = 0xF8`), lane-count select (`0x80`:
//! `0x01` = 2-lane, `0x03` = 4-lane), and reset/sleep delays follow the Fitipower JD9365DA
//! datasheet, MIPI DCS specification, and Linux v6.12
//! `drivers/gpu/drm/panel/panel-jadard-jd9365da-h3.c`.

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

/// Expected 3-byte `RDDID` (`0x04`) response for a JD9365DA controller.
pub const EXPECTED_ID: [u8; 3] = [0x93, 0x65, 0x04];

/// Default MIPI-DSI timing profile (800x1280 ~60 Hz RGB888 at 68 MHz pixel clock).
pub const DEFAULT_TIMING: DisplayTimingProfile = DisplayTimingProfile::video(
    DisplayBusKind::MipiDsi,
    800,
    1280,
    20,
    20,
    20,
    12,
    20,
    4,
    68_000,
    24,
);

/// Page 0 extended-register unlock password (`0xE1`, `0xE2`, `0xE3`).
const PASSWD_BYTES: [u8; 3] = [0x93, 0x65, 0xF8];

/// Reset timing constants (milliseconds), matching Linux `panel-jadard-jd9365da-h3.c`.
const RESET_PRE_HIGH_MS: u32 = 5;
const RESET_LOW_MS: u32 = 10;
const RESET_POST_HIGH_MS: u32 = 130;

/// Standard MIPI DCS sleep-out / sleep-in and display-on settle delays (milliseconds).
const SLEEP_DELAY_MS: u32 = 120;
const DISPON_DELAY_MS: u32 = 20;

/// JD9365DA and MIPI DCS command opcodes.
pub mod cmd {
    /// Software reset.
    pub const SWRESET: u8 = 0x01;
    /// Read Display Identification Information (3 bytes: `[0x93, 0x65, 0x04]`).
    pub const RDDID: u8 = 0x04;
    /// Read Display Power Mode (1 byte; `0x9C` = booster on, sleep out, normal, display on).
    pub const RDDPM: u8 = 0x0A;
    /// Enter sleep mode.
    pub const SLPIN: u8 = 0x10;
    /// Exit sleep mode (120 ms settle).
    pub const SLPOUT: u8 = 0x11;
    /// Display off.
    pub const DISPOFF: u8 = 0x28;
    /// Display on (20 ms settle).
    pub const DISPON: u8 = 0x29;
    /// Tearing effect line off.
    pub const TEOFF: u8 = 0x34;
    /// Tearing effect line on (1 parameter: mode `0x00` = V-blank, `0x01` = V+H-blank).
    pub const TEON: u8 = 0x35;
    /// Memory data access control (scan direction / RGB-BGR order).
    pub const MADCTL: u8 = 0x36;
    /// Interface pixel format (`0x55` = RGB565, `0x66` = RGB666, `0x77` = RGB888).
    pub const COLMOD: u8 = 0x3A;
    /// Page 0 MIPI-DSI data-lane count select (`0x01` = 2 lanes, `0x03` = 4 lanes).
    pub const LANE_CFG: u8 = 0x80;
    /// Register page select (`0x00`..=`0x04`).
    pub const SWITCH_PAGE: u8 = 0xE0;
    /// Page 0 password byte 1 (`0x93`).
    pub const PASSWD1: u8 = 0xE1;
    /// Page 0 password byte 2 (`0x65`).
    pub const PASSWD2: u8 = 0xE2;
    /// Page 0 password byte 3 (`0xF8`).
    pub const PASSWD3: u8 = 0xE3;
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

/// Active MIPI-DSI data lane configuration written to Page 0 register `0x80`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum DsiLanes {
    /// 2 MIPI-DSI data lanes (`0x80 = 0x01`).
    #[default]
    Lanes2 = 0x01,
    /// 4 MIPI-DSI data lanes (`0x80 = 0x03`).
    Lanes4 = 0x03,
}

impl DsiLanes {
    /// Register value written to Page 0 `LANE_CFG` (`0x80`).
    pub const fn reg_value(self) -> u8 {
        self as u8
    }

    /// Number of active data lanes (`2` or `4`).
    pub const fn count(self) -> u8 {
        match self {
            Self::Lanes2 => 2,
            Self::Lanes4 => 4,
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

/// Panel configuration passed to [`Jd9365::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelConfig {
    /// Active MIPI-DSI data lanes (2 or 4).
    pub lanes: DsiLanes,
    /// Interface pixel format written to `COLMOD` (`0x3A`).
    pub format: ColorFormat,
    /// Optional `MADCTL` (`0x36`) value applied after the glass table (`None` leaves it alone).
    pub madctl: Option<u8>,
    /// When `true` (default), [`Jd9365::init`] verifies `RDDID == [0x93, 0x65, 0x04]` over BTA
    /// before writing the glass table. Set `false` on write-only DSI links without BTA.
    pub verify_id: bool,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            lanes: DsiLanes::Lanes2,
            format: ColorFormat::Rgb888,
            madctl: None,
            verify_id: true,
        }
    }
}

/// Fitipower JD9365DA MIPI-DSI panel controller driver.
#[derive(Debug)]
pub struct Jd9365<B> {
    bus: B,
    config: PanelConfig,
    timing: DisplayTimingProfile,
}

impl<B> Jd9365<B> {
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

    /// Pulses the active-low panel reset pin (`high 5 ms -> low 10 ms -> high 130 ms`).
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

impl<B> DisplayTimingInfo for Jd9365<B> {
    fn display_timing(&self) -> DisplayTimingProfile {
        self.timing
    }
}

impl<B: DsiCommandBus> Jd9365<B> {
    /// Reads the 3-byte `RDDID` (`0x04`) identification response over BTA.
    pub fn read_id(&mut self) -> Result<[u8; 3]> {
        let mut id = [0u8; 3];
        self.dcs_read(cmd::RDDID, &mut id)?;
        Ok(id)
    }

    /// Verifies that the panel responds to `RDDID` (`0x04`) with [`EXPECTED_ID`]
    /// (`[0x93, 0x65, 0x04]`). Returns `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<()> {
        if self.read_id()? != EXPECTED_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Reads the 1-byte `RDDPM` (`0x0A`) Display Power Mode status register over BTA.
    pub fn read_power_mode(&mut self) -> Result<PowerMode> {
        let raw = self.bus.dcs_read_u8(cmd::RDDPM).map_err(dsi_status)?;
        Ok(PowerMode(raw))
    }

    /// Selects extended register `page` (`0xE0 = [page]`).
    pub fn select_page(&mut self, page: u8) -> Result<()> {
        self.dcs_write(cmd::SWITCH_PAGE, &[page])
    }

    /// Selects Page 0 and writes the JD9365DA Page 0 password (`0xE1..=0xE3`).
    pub fn unlock_page0(&mut self) -> Result<()> {
        self.select_page(0x00)?;
        self.dcs_write(cmd::PASSWD1, &[PASSWD_BYTES[0]])?;
        self.dcs_write(cmd::PASSWD2, &[PASSWD_BYTES[1]])?;
        self.dcs_write(cmd::PASSWD3, &[PASSWD_BYTES[2]])
    }

    /// Unlocks Page 0 and configures the active MIPI-DSI data lane count (`0x80`).
    pub fn set_lanes(&mut self, lanes: DsiLanes) -> Result<()> {
        self.unlock_page0()?;
        self.dcs_write(cmd::LANE_CFG, &[lanes.reg_value()])
    }

    /// Initializes the panel using a caller-supplied glass `table`:
    ///
    /// 1. When `config.verify_id` is set, probes `RDDID` (`0x04`) and returns `NO_DEVICE`
    ///    before sending any writes if the ID does not match `[0x93, 0x65, 0x04]`.
    /// 2. Replays every entry in `table` verbatim with its per-command delay (never stripping
    ///    parameter bytes by opcode, so non-zero page registers that share `0x11` / `0x29`
    ///    opcodes — such as Page 2 GIP registers `(0x11, 0x4B)` and `(0x29, 0x48)` — are sent as
    ///    1-parameter DCS writes rather than 0-parameter `SLPOUT` / `DISPON`).
    /// 3. Switches to Page 0, unlocks it, and writes `config.lanes` to `0x80`.
    /// 4. Writes `COLMOD` (`0x3A`) and optional `MADCTL` (`0x36`).
    /// 5. Sends `SLPOUT` (`0x11`, 120 ms wait) and `DISPON` (`0x29`, 20 ms wait).
    pub fn init<D: DelayNs>(&mut self, table: &[InitCmd<'_>], delay: &mut D) -> Result<()> {
        if self.config.verify_id {
            self.probe()?;
        }

        for entry in table {
            self.dcs_write(entry.cmd, entry.params)?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms));
            }
        }

        self.set_lanes(self.config.lanes)?;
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

    /// Enables tearing-effect output (`Some(mode)` -> `TEON`) or disables it (`None` -> `TEOFF`).
    pub fn set_tearing_effect(&mut self, mode: Option<u8>) -> Result<()> {
        match mode {
            Some(m) => self.dcs_write(cmd::TEON, &[m]),
            None => self.dcs_write(cmd::TEOFF, &[]),
        }
    }

    /// Writes `COLMOD` (`0x3A`) to change the interface pixel format and updates the active timing
    /// depth.
    pub fn set_pixel_format(&mut self, format: ColorFormat) -> Result<()> {
        self.dcs_write(cmd::COLMOD, &[format.colmod()])?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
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
impl<B: lemnos_hal::AsyncDsiCommandBus> Jd9365<B> {
    /// Async twin of [`read_id`](Self::read_id).
    pub async fn read_id_async(&mut self) -> Result<[u8; 3]> {
        let mut id = [0u8; 3];
        self.dcs_read_async(cmd::RDDID, &mut id).await?;
        Ok(id)
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.read_id_async().await? != EXPECTED_ID {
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
        self.dcs_write_async(cmd::SWITCH_PAGE, &[page]).await
    }

    /// Async twin of [`unlock_page0`](Self::unlock_page0).
    pub async fn unlock_page0_async(&mut self) -> Result<()> {
        self.select_page_async(0x00).await?;
        self.dcs_write_async(cmd::PASSWD1, &[PASSWD_BYTES[0]])
            .await?;
        self.dcs_write_async(cmd::PASSWD2, &[PASSWD_BYTES[1]])
            .await?;
        self.dcs_write_async(cmd::PASSWD3, &[PASSWD_BYTES[2]]).await
    }

    /// Async twin of [`set_lanes`](Self::set_lanes).
    pub async fn set_lanes_async(&mut self, lanes: DsiLanes) -> Result<()> {
        self.unlock_page0_async().await?;
        self.dcs_write_async(cmd::LANE_CFG, &[lanes.reg_value()])
            .await
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[InitCmd<'_>],
        delay: &mut D,
    ) -> Result<()> {
        if self.config.verify_id {
            self.probe_async().await?;
        }

        for entry in table {
            self.dcs_write_async(entry.cmd, entry.params).await?;
            if entry.delay_ms > 0 {
                delay.delay_ms(u32::from(entry.delay_ms)).await;
            }
        }

        self.set_lanes_async(self.config.lanes).await?;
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

    /// Async twin of [`set_tearing_effect`](Self::set_tearing_effect).
    pub async fn set_tearing_effect_async(&mut self, mode: Option<u8>) -> Result<()> {
        match mode {
            Some(m) => self.dcs_write_async(cmd::TEON, &[m]).await,
            None => self.dcs_write_async(cmd::TEOFF, &[]).await,
        }
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: ColorFormat) -> Result<()> {
        self.dcs_write_async(cmd::COLMOD, &[format.colmod()])
            .await?;
        self.config.format = format;
        self.timing.bpp = format.bpp();
        Ok(())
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
