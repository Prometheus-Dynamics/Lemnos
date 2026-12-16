//! Generic, board-agnostic Sitronix ST7789-family display panel driver (ST7789V, ST7789V2,
//! ST7789V3, ST7789T) over any [`CommandBus`], implementing [`Display`].
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the controller over its [`CommandBus`] (and, when asked by the
//! caller, pulses a caller-supplied reset pin and delay). Pin maps, SPI clocks, chip-select
//! wiring, backlights and board-specific glass tuning belong to the board crate.
//!
//! Command opcodes, `MADCTL` bit definitions, `COLMOD` 16-bit RGB565 encoding (`0x55`),
//! 240x320 GRAM dimensions and reset/sleep-out wait times follow the Sitronix ST7789V / ST7789V3
//! datasheets and MIPI DCS.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::digital::OutputPin;
use lemnos_hal::{CommandBus, ErrorKind, HalError};

pub use lemnos_contract_display::{
    Display, DisplayBusKind, DisplayInfo, DisplayTimingError, DisplayTimingInfo,
    DisplayTimingMetrics, DisplayTimingProfile, PanelBusValidator, PixelFormat, Result, Status,
    Window,
};

/// Native GRAM width of the ST7789 controller in pixels.
pub const GRAM_WIDTH: u16 = 240;

/// Native GRAM height of the ST7789 controller in pixels.
pub const GRAM_HEIGHT: u16 = 320;

/// Default stack scratch size used by [`St7789::fill_color`] (256 RGB565 pixels per bus write).
pub const FILL_CHUNK_BYTES: usize = 512;

/// Default SPI bus clock in MHz reported by [`DisplayTimingInfo`] until overridden.
pub const DEFAULT_SPI_CLOCK_MHZ: u32 = 40;

/// Standard Sitronix ST7789 / MIPI DCS command opcodes.
pub mod cmd {
    /// Software reset.
    pub const SWRESET: u8 = 0x01;
    /// Enter sleep mode.
    pub const SLPIN: u8 = 0x10;
    /// Exit sleep mode.
    pub const SLPOUT: u8 = 0x11;
    /// Normal display mode on.
    pub const NORON: u8 = 0x13;
    /// Display colour inversion off.
    pub const INVOFF: u8 = 0x20;
    /// Display colour inversion on.
    pub const INVON: u8 = 0x21;
    /// Display output off.
    pub const DISPOFF: u8 = 0x28;
    /// Display output on.
    pub const DISPON: u8 = 0x29;
    /// Column address set (`[xs_hi, xs_lo, xe_hi, xe_lo]`).
    pub const CASET: u8 = 0x2A;
    /// Row address set (`[ys_hi, ys_lo, ye_hi, ye_lo]`).
    pub const RASET: u8 = 0x2B;
    /// Memory write (pixel stream follows in data mode).
    pub const RAMWR: u8 = 0x2C;
    /// Memory data access control (`MY | MX | MV | ML | RGB | MH`).
    pub const MADCTL: u8 = 0x36;
    /// Interface pixel format (`0x55` = 16-bit RGB565).
    pub const COLMOD: u8 = 0x3A;
}

/// `MADCTL` bit flags (Sitronix ST7789 datasheet, section `MADCTL (36h)`).
const MADCTL_MY: u8 = 1 << 7;
const MADCTL_MX: u8 = 1 << 6;
const MADCTL_MV: u8 = 1 << 5;
const MADCTL_BGR: u8 = 1 << 3;

/// `COLMOD` value for 65K-colour, 16-bit/pixel RGB565 MCU interface.
const COLMOD_RGB565: u8 = 0x55;

/// Datasheet timing margins in milliseconds.
const HARD_RESET_LOW_MS: u32 = 10;
const HARD_RESET_WAIT_MS: u32 = 120;
const SWRESET_WAIT_MS: u32 = 150;
const SLPOUT_WAIT_MS: u32 = 120;
const SLPIN_WAIT_MS: u32 = 5;
const MODE_WAIT_MS: u32 = 10;

/// Sub-pixel colour order wired on the panel (`MADCTL` bit 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorOrder {
    /// Red-green-blue (`MADCTL` bit 3 = 0).
    #[default]
    Rgb,
    /// Blue-green-red (`MADCTL` bit 3 = 1).
    Bgr,
}

/// Clockwise rotation of logical display coordinates relative to the panel's native portrait GRAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    /// Native portrait (`MY=0, MX=0, MV=0`).
    #[default]
    Deg0,
    /// 90 degrees clockwise (`MY=0, MX=1, MV=1`).
    Deg90,
    /// 180 degrees (`MY=1, MX=1, MV=0`).
    Deg180,
    /// 270 degrees clockwise / 90 degrees counter-clockwise (`MY=1, MX=0, MV=1`).
    Deg270,
}

impl Rotation {
    /// `(my, mx, mv)` scan bits for this clockwise rotation.
    const fn scan_bits(self) -> (bool, bool, bool) {
        match self {
            Self::Deg0 => (false, false, false),
            Self::Deg90 => (false, true, true),
            Self::Deg180 => (true, true, false),
            Self::Deg270 => (true, false, true),
        }
    }

    /// Whether this rotation exchanges the width and height axes.
    pub const fn swaps_axes(self) -> bool {
        matches!(self, Self::Deg90 | Self::Deg270)
    }
}

/// Panel geometry, GRAM offsets, sub-pixel order, inversion and orientation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PanelConfig {
    /// Visible width in the panel's native portrait orientation (`1..=240`).
    pub width: u16,
    /// Visible height in the panel's native portrait orientation (`1..=320`).
    pub height: u16,
    /// Native column offset inside the 240-column GRAM.
    pub x_offset: u16,
    /// Native row offset inside the 320-row GRAM.
    pub y_offset: u16,
    /// Sub-pixel colour order (`Rgb` or `Bgr`).
    pub color_order: ColorOrder,
    /// Whether display colour inversion (`INVON`) is enabled; IPS panels typically set `true`.
    pub invert: bool,
    /// Clockwise logical rotation.
    pub rotation: Rotation,
    /// Flips native column scan order (XORed with `rotation`'s `MX` bit).
    pub mirror_x: bool,
    /// Flips native row scan order (XORed with `rotation`'s `MY` bit).
    pub mirror_y: bool,
}

impl PanelConfig {
    /// A panel of `width` by `height` in native portrait orientation, zero offsets, RGB order,
    /// inversion off, no rotation or mirroring.
    pub const fn new(width: u16, height: u16) -> Self {
        Self {
            width,
            height,
            x_offset: 0,
            y_offset: 0,
            color_order: ColorOrder::Rgb,
            invert: false,
            rotation: Rotation::Deg0,
            mirror_x: false,
            mirror_y: false,
        }
    }

    /// Sets the visible panel's native GRAM offsets.
    pub const fn with_offset(mut self, x_offset: u16, y_offset: u16) -> Self {
        self.x_offset = x_offset;
        self.y_offset = y_offset;
        self
    }

    /// Sets the panel sub-pixel colour order.
    pub const fn with_color_order(mut self, color_order: ColorOrder) -> Self {
        self.color_order = color_order;
        self
    }

    /// Enables or disables display colour inversion (`INVON` / `INVOFF`).
    pub const fn with_invert(mut self, invert: bool) -> Self {
        self.invert = invert;
        self
    }

    /// Sets the logical clockwise rotation.
    pub const fn with_rotation(mut self, rotation: Rotation) -> Self {
        self.rotation = rotation;
        self
    }

    /// Sets native column/row mirroring (XORed with `rotation`'s `MX`/`MY` bits).
    pub const fn with_mirror(mut self, mirror_x: bool, mirror_y: bool) -> Self {
        self.mirror_x = mirror_x;
        self.mirror_y = mirror_y;
        self
    }

    /// Whether the visible rectangle is non-empty and fits within the controller's 240x320 GRAM.
    pub const fn is_valid(&self) -> bool {
        if self.width == 0 || self.height == 0 {
            return false;
        }
        let Some(right) = self.x_offset.checked_add(self.width) else {
            return false;
        };
        let Some(bottom) = self.y_offset.checked_add(self.height) else {
            return false;
        };
        right <= GRAM_WIDTH && bottom <= GRAM_HEIGHT
    }

    /// Active `(width, height)` in the configured rotation.
    pub const fn active_size(&self) -> (u16, u16) {
        if self.rotation.swaps_axes() {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    /// Effective `(my, mx, mv)` bits after applying rotation and native mirroring.
    const fn effective_scan(&self) -> (bool, bool, bool) {
        let (my, mx, mv) = self.rotation.scan_bits();
        (my ^ self.mirror_y, mx ^ self.mirror_x, mv)
    }

    /// Encoded `MADCTL` register byte for this configuration.
    pub const fn madctl(&self) -> u8 {
        let (my, mx, mv) = self.effective_scan();
        let mut value = 0u8;
        if my {
            value |= MADCTL_MY;
        }
        if mx {
            value |= MADCTL_MX;
        }
        if mv {
            value |= MADCTL_MV;
        }
        if matches!(self.color_order, ColorOrder::Bgr) {
            value |= MADCTL_BGR;
        }
        value
    }

    /// `(col_offset, row_offset)` to add to logical `(x, y)` coordinates for `CASET` / `RASET`,
    /// accounting for `MX`/`MY` direction flips and `MV` axis exchange inside the 240x320 GRAM.
    pub const fn active_offsets(&self) -> (u16, u16) {
        let (my, mx, mv) = self.effective_scan();
        let native_x = if mx {
            GRAM_WIDTH
                .saturating_sub(self.width)
                .saturating_sub(self.x_offset)
        } else {
            self.x_offset
        };
        let native_y = if my {
            GRAM_HEIGHT
                .saturating_sub(self.height)
                .saturating_sub(self.y_offset)
        } else {
            self.y_offset
        };
        if mv {
            (native_y, native_x)
        } else {
            (native_x, native_y)
        }
    }
}

/// Generic Sitronix ST7789-family panel driver over any [`CommandBus`].
#[derive(Debug)]
pub struct St7789<B> {
    bus: B,
    config: PanelConfig,
    /// Remaining pixel bytes expected in the active `RAMWR` window.
    remaining_bytes: usize,
    /// Configured SPI serial clock in MHz reported by [`DisplayTimingInfo`].
    spi_clock_mhz: u32,
}

impl<B> St7789<B> {
    /// Creates a driver for a panel with `config` on `bus` without touching hardware yet.
    ///
    /// Call [`init`](Self::init) (and optionally [`hard_reset`](Self::hard_reset) first) before
    /// writing pixels. Returns `INVALID_ARGUMENT` if `config` does not fit the 240x320 GRAM.
    pub fn new(bus: B, config: PanelConfig) -> Result<Self> {
        if !config.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            config,
            remaining_bytes: 0,
            spi_clock_mhz: DEFAULT_SPI_CLOCK_MHZ,
        })
    }

    /// Sets the SPI serial clock in MHz reported by [`DisplayTimingInfo`].
    pub const fn with_spi_clock_mhz(mut self, mhz: u32) -> Self {
        self.spi_clock_mhz = mhz;
        self
    }

    /// Returns the configured SPI serial clock in MHz.
    pub const fn spi_clock_mhz(&self) -> u32 {
        self.spi_clock_mhz
    }

    /// Updates the SPI serial clock in MHz reported by [`DisplayTimingInfo`].
    pub fn set_spi_clock_mhz(&mut self, mhz: u32) {
        self.spi_clock_mhz = mhz;
    }

    /// The current panel configuration.
    pub const fn config(&self) -> PanelConfig {
        self.config
    }

    /// The underlying command bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// The underlying command bus, mutably.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Active geometry and native wire pixel format (`PixelFormat::Rgb565Be`) in the current
    /// rotation. Works for both blocking and async buses.
    pub const fn display_info(&self) -> DisplayInfo {
        let (width, height) = self.config.active_size();
        DisplayInfo {
            width,
            height,
            format: PixelFormat::Rgb565Be,
        }
    }

    /// Gives the command bus back.
    pub fn release(self) -> B {
        self.bus
    }

    /// Validates `window` and computes big-endian `CASET`/`RASET` parameter bytes and total
    /// expected pixel byte count.
    fn compute_window(&self, window: Window) -> Result<([u8; 4], [u8; 4], usize)> {
        let (w, h) = self.config.active_size();
        if !window.fits_in(w, h) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let (x_end, y_end) = window.end_inclusive().ok_or(Status::INVALID_ARGUMENT)?;
        let (col_off, row_off) = self.config.active_offsets();
        let xs = window
            .x
            .checked_add(col_off)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let xe = x_end.checked_add(col_off).ok_or(Status::INVALID_ARGUMENT)?;
        let ys = window
            .y
            .checked_add(row_off)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let ye = y_end.checked_add(row_off).ok_or(Status::INVALID_ARGUMENT)?;
        let total_bytes = window
            .checked_pixel_bytes(PixelFormat::Rgb565Be)
            .ok_or(Status::INVALID_ARGUMENT)?;

        let [xs_hi, xs_lo] = xs.to_be_bytes();
        let [xe_hi, xe_lo] = xe.to_be_bytes();
        let [ys_hi, ys_lo] = ys.to_be_bytes();
        let [ye_hi, ye_lo] = ye.to_be_bytes();
        Ok((
            [xs_hi, xs_lo, xe_hi, xe_lo],
            [ys_hi, ys_lo, ye_hi, ye_lo],
            total_bytes,
        ))
    }

    /// Checks that `pixels` is an even number of bytes and fits within the active window budget.
    #[inline]
    fn check_pixels(&self, pixels: &[u8]) -> Result<()> {
        if !pixels
            .len()
            .is_multiple_of(PixelFormat::Rgb565Be.bytes_per_pixel())
            || pixels.len() > self.remaining_bytes
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }

    /// Validates a strided sub-rectangle blit against the active display bounds, stride
    /// alignment/width, and caller's `framebuffer` length before any bus command is sent.
    fn validate_strided_blit(
        &self,
        window: Window,
        framebuffer_len: usize,
        src_stride_bytes: usize,
    ) -> Result<StridedLayout> {
        let (w, h) = self.config.active_size();
        if !window.fits_in(w, h) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bpp = PixelFormat::Rgb565Be.bytes_per_pixel();
        if !src_stride_bytes.is_multiple_of(bpp) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let row_bytes = usize::from(window.width)
            .checked_mul(bpp)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let x_byte_off = usize::from(window.x)
            .checked_mul(bpp)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let row_end = x_byte_off
            .checked_add(row_bytes)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if src_stride_bytes < row_end {
            return Err(Status::INVALID_ARGUMENT);
        }
        let first_row = usize::from(window.y);
        let rows = usize::from(window.height);
        let last_row = first_row
            .checked_add(rows - 1)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let last_row_start = last_row
            .checked_mul(src_stride_bytes)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let required_len = last_row_start
            .checked_add(row_end)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if required_len > framebuffer_len {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(StridedLayout {
            first_row,
            rows,
            x_byte_off,
            row_bytes,
            stride: src_stride_bytes,
            contiguous: x_byte_off == 0 && row_bytes == src_stride_bytes,
        })
    }
}

struct StridedLayout {
    first_row: usize,
    rows: usize,
    x_byte_off: usize,
    row_bytes: usize,
    stride: usize,
    contiguous: bool,
}

impl<B: CommandBus> St7789<B> {
    /// Pulses an active-low hardware reset pin (low 10 ms, then high + 120 ms wait).
    pub fn hard_reset<P: OutputPin, D: DelayNs>(
        &mut self,
        rst: &mut P,
        delay: &mut D,
    ) -> Result<()> {
        self.remaining_bytes = 0;
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS);
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_WAIT_MS);
        Ok(())
    }

    /// Runs the standard ST7789 initialization sequence (`SWRESET`, `SLPOUT`, `COLMOD=RGB565`,
    /// `MADCTL`, `INVON`/`INVOFF`, `NORON`, `DISPON`).
    pub fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.init_with_setup(delay, false, |_| Ok(()))
    }

    /// Runs the ST7789 initialization sequence with optional software reset (`skip_swreset`) and a
    /// pre-`DISPON` hook `setup` (invoked after `SLPOUT`, `COLMOD`, `MADCTL`, and
    /// `INVON`/`INVOFF`, and before `NORON` + `DISPON`).
    ///
    /// Use this when a panel has already been hardware-reset (`skip_swreset = true`) or requires
    /// glass-specific power, VCOM, gate, porch, or gamma registers before display output turns on.
    pub fn init_with_setup<D, F>(
        &mut self,
        delay: &mut D,
        skip_swreset: bool,
        setup: F,
    ) -> Result<()>
    where
        D: DelayNs,
        F: FnOnce(&mut B) -> core::result::Result<(), B::Error>,
    {
        self.remaining_bytes = 0;
        if !skip_swreset {
            self.bus
                .write_command(cmd::SWRESET, &[])
                .map_err(bus_status)?;
            delay.delay_ms(SWRESET_WAIT_MS);
        }

        self.bus
            .write_command(cmd::SLPOUT, &[])
            .map_err(bus_status)?;
        delay.delay_ms(SLPOUT_WAIT_MS);

        self.bus
            .write_command(cmd::COLMOD, &[COLMOD_RGB565])
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::MADCTL, &[self.config.madctl()])
            .map_err(bus_status)?;

        let inv_cmd = if self.config.invert {
            cmd::INVON
        } else {
            cmd::INVOFF
        };
        self.bus.write_command(inv_cmd, &[]).map_err(bus_status)?;

        setup(&mut self.bus).map_err(bus_status)?;

        self.bus
            .write_command(cmd::NORON, &[])
            .map_err(bus_status)?;
        delay.delay_ms(MODE_WAIT_MS);

        self.bus
            .write_command(cmd::DISPON, &[])
            .map_err(bus_status)?;
        delay.delay_ms(MODE_WAIT_MS);
        Ok(())
    }

    /// Switches display output on (`DISPON`) or off (`DISPOFF`).
    pub fn set_display_on(&mut self, on: bool) -> Result<()> {
        self.remaining_bytes = 0;
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.bus.write_command(opcode, &[]).map_err(bus_status)
    }

    /// Enters (`SLPIN`) or exits (`SLPOUT`) sleep mode and waits the datasheet settling time.
    pub fn set_sleep<D: DelayNs>(&mut self, sleep: bool, delay: &mut D) -> Result<()> {
        self.remaining_bytes = 0;
        if sleep {
            self.bus
                .write_command(cmd::SLPIN, &[])
                .map_err(bus_status)?;
            delay.delay_ms(SLPIN_WAIT_MS);
        } else {
            self.bus
                .write_command(cmd::SLPOUT, &[])
                .map_err(bus_status)?;
            delay.delay_ms(SLPOUT_WAIT_MS);
        }
        Ok(())
    }

    /// Updates display colour inversion (`INVON` / `INVOFF`).
    pub fn set_inversion(&mut self, invert: bool) -> Result<()> {
        self.remaining_bytes = 0;
        let opcode = if invert { cmd::INVON } else { cmd::INVOFF };
        self.bus.write_command(opcode, &[]).map_err(bus_status)?;
        self.config.invert = invert;
        Ok(())
    }

    /// Updates logical rotation and writes the corresponding `MADCTL` value.
    pub fn set_rotation(&mut self, rotation: Rotation) -> Result<()> {
        self.remaining_bytes = 0;
        let next = self.config.with_rotation(rotation);
        self.bus
            .write_command(cmd::MADCTL, &[next.madctl()])
            .map_err(bus_status)?;
        self.config = next;
        Ok(())
    }

    /// Sends a raw controller command and optional parameter bytes (for example glass-specific
    /// VCOM or gamma tuning supplied by a board crate). Clears any active pixel window.
    pub fn write_command(&mut self, command: u8, data: &[u8]) -> Result<()> {
        self.remaining_bytes = 0;
        self.bus.write_command(command, data).map_err(bus_status)
    }

    /// Fills `window` with one pre-encoded big-endian RGB565 pixel without allocating, using a
    /// [`FILL_CHUNK_BYTES`]-byte stack buffer.
    pub fn fill_color(&mut self, window: Window, rgb565_be: [u8; 2]) -> Result<()> {
        let mut chunk = [0u8; FILL_CHUNK_BYTES];
        self.fill_color_with_buf(window, rgb565_be, &mut chunk)
    }

    /// Fills `window` with one pre-encoded big-endian RGB565 pixel using a caller-supplied scratch
    /// buffer (for example a larger static or row buffer to reduce chip-select transactions).
    ///
    /// Returns `INVALID_ARGUMENT` if `scratch.len() < 2` or `window` is invalid. An odd trailing
    /// byte in `scratch` is ignored.
    pub fn fill_color_with_buf(
        &mut self,
        window: Window,
        rgb565_be: [u8; 2],
        scratch: &mut [u8],
    ) -> Result<()> {
        let usable = scratch.len() & !1;
        if usable == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.set_window(window)?;
        let buf = &mut scratch[..usable];
        let initial = self.remaining_bytes.min(usable);
        fill_rgb565_pattern(&mut buf[..initial], rgb565_be);
        while self.remaining_bytes > 0 {
            let n = self.remaining_bytes.min(usable);
            self.write_pixels(&buf[..n])?;
        }
        Ok(())
    }

    /// Streams only the dirty sub-rectangle `window` from a strided `Rgb565Be` `framebuffer`,
    /// coalescing multiple narrow rows into `scratch` so each SPI/DMA transfer carries as many
    /// rows as fit instead of one bus transaction per row.
    ///
    /// Full-width contiguous bands stream directly from `framebuffer` with zero copy (ignoring
    /// `scratch`). When `scratch.len() < window.width * 2`, falls back to row-by-row streaming.
    pub fn blit_window_strided_buffered(
        &mut self,
        window: Window,
        framebuffer: &[u8],
        src_stride_bytes: usize,
        scratch: &mut [u8],
    ) -> Result<()> {
        let layout = self.validate_strided_blit(window, framebuffer.len(), src_stride_bytes)?;
        self.set_window(window)?;
        if layout.contiguous {
            let start = layout.first_row * layout.stride;
            let total = layout.rows * layout.row_bytes;
            return self.write_pixels(&framebuffer[start..start + total]);
        }
        let rows_per_batch = scratch.len() / layout.row_bytes;
        if rows_per_batch <= 1 {
            for r in 0..layout.rows {
                let start = (layout.first_row + r) * layout.stride + layout.x_byte_off;
                self.write_pixels(&framebuffer[start..start + layout.row_bytes])?;
            }
            return Ok(());
        }
        let mut r = 0;
        while r < layout.rows {
            let batch = (layout.rows - r).min(rows_per_batch);
            let mut off = 0;
            for i in 0..batch {
                let start = (layout.first_row + r + i) * layout.stride + layout.x_byte_off;
                let end = off + layout.row_bytes;
                scratch[off..end].copy_from_slice(&framebuffer[start..start + layout.row_bytes]);
                off = end;
            }
            self.write_pixels(&scratch[..off])?;
            r += batch;
        }
        Ok(())
    }

    /// Streams only the dirty sub-rectangle `window` directly from a strided `Rgb565Be`
    /// `framebuffer` (`src_stride_bytes` bytes per source row), with zero bounce buffer and zero
    /// allocation.
    ///
    /// Full-width dirty bands (`window.x == 0` and `window.width * 2 == src_stride_bytes`) are
    /// streamed in a single contiguous `write_pixels` call; narrower sub-rectangles stream one
    /// slice per dirty row. All bounds and stride checks run before touching the bus.
    pub fn blit_window_strided(
        &mut self,
        window: Window,
        framebuffer: &[u8],
        src_stride_bytes: usize,
    ) -> Result<()> {
        let layout = self.validate_strided_blit(window, framebuffer.len(), src_stride_bytes)?;
        self.set_window(window)?;
        if layout.contiguous {
            let start = layout.first_row * layout.stride;
            let total = layout.rows * layout.row_bytes;
            return self.write_pixels(&framebuffer[start..start + total]);
        }
        for r in 0..layout.rows {
            let start = (layout.first_row + r) * layout.stride + layout.x_byte_off;
            self.write_pixels(&framebuffer[start..start + layout.row_bytes])?;
        }
        Ok(())
    }
}

impl<B> DisplayTimingInfo for St7789<B> {
    fn display_timing(&self) -> DisplayTimingProfile {
        let info = self.display_info();
        let bpp = match info.format {
            PixelFormat::Rgb565Be | PixelFormat::Rgb565Le => 16,
            PixelFormat::Rgb888 => 24,
        };
        DisplayTimingProfile::spi(info.width, info.height, self.spi_clock_mhz, bpp)
    }
}

impl<B: CommandBus> Display for St7789<B> {
    fn info(&mut self) -> Result<DisplayInfo> {
        Ok(self.display_info())
    }

    fn set_window(&mut self, window: Window) -> Result<()> {
        let (caset, raset, total_bytes) = self.compute_window(window)?;
        self.remaining_bytes = 0;

        self.bus
            .write_command(cmd::CASET, &caset)
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::RASET, &raset)
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::RAMWR, &[])
            .map_err(bus_status)?;

        self.remaining_bytes = total_bytes;
        Ok(())
    }

    #[inline]
    fn write_pixels(&mut self, pixels: &[u8]) -> Result<()> {
        if pixels.is_empty() {
            return Ok(());
        }
        self.check_pixels(pixels)?;
        if let Err(err) = self.bus.write_data(pixels) {
            self.remaining_bytes = 0;
            return Err(bus_status(err));
        }
        self.remaining_bytes -= pixels.len();
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::AsyncCommandBus> St7789<B> {
    /// Pulses an active-low hardware reset pin asynchronously (low 10 ms, then high + 120 ms wait).
    pub async fn hard_reset_async<P: OutputPin, D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        rst: &mut P,
        delay: &mut D,
    ) -> Result<()> {
        self.remaining_bytes = 0;
        rst.set_low().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_LOW_MS).await;
        rst.set_high().map_err(pin_status)?;
        delay.delay_ms(HARD_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Runs the standard ST7789 initialization sequence asynchronously over
    /// [`AsyncCommandBus`](lemnos_hal::AsyncCommandBus).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.init_with_setup_async(delay, false, async |_| Ok(()))
            .await
    }

    /// Runs the ST7789 initialization sequence asynchronously with optional software reset
    /// (`skip_swreset`) and an async pre-`DISPON` hook `setup` (invoked after `SLPOUT`, `COLMOD`,
    /// `MADCTL`, and `INVON`/`INVOFF`, and before `NORON` + `DISPON`).
    pub async fn init_with_setup_async<D, F>(
        &mut self,
        delay: &mut D,
        skip_swreset: bool,
        setup: F,
    ) -> Result<()>
    where
        D: lemnos_hal::asynch::delay::DelayNs,
        F: core::ops::AsyncFnOnce(&mut B) -> core::result::Result<(), B::Error>,
    {
        self.remaining_bytes = 0;
        if !skip_swreset {
            self.bus
                .write_command(cmd::SWRESET, &[])
                .await
                .map_err(bus_status)?;
            delay.delay_ms(SWRESET_WAIT_MS).await;
        }

        self.bus
            .write_command(cmd::SLPOUT, &[])
            .await
            .map_err(bus_status)?;
        delay.delay_ms(SLPOUT_WAIT_MS).await;

        self.bus
            .write_command(cmd::COLMOD, &[COLMOD_RGB565])
            .await
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::MADCTL, &[self.config.madctl()])
            .await
            .map_err(bus_status)?;

        let inv_cmd = if self.config.invert {
            cmd::INVON
        } else {
            cmd::INVOFF
        };
        self.bus
            .write_command(inv_cmd, &[])
            .await
            .map_err(bus_status)?;

        setup(&mut self.bus).await.map_err(bus_status)?;

        self.bus
            .write_command(cmd::NORON, &[])
            .await
            .map_err(bus_status)?;
        delay.delay_ms(MODE_WAIT_MS).await;

        self.bus
            .write_command(cmd::DISPON, &[])
            .await
            .map_err(bus_status)?;
        delay.delay_ms(MODE_WAIT_MS).await;
        Ok(())
    }

    /// Switches display output on (`DISPON`) or off (`DISPOFF`) asynchronously.
    pub async fn set_display_on_async(&mut self, on: bool) -> Result<()> {
        self.remaining_bytes = 0;
        let opcode = if on { cmd::DISPON } else { cmd::DISPOFF };
        self.bus
            .write_command(opcode, &[])
            .await
            .map_err(bus_status)
    }

    /// Enters (`SLPIN`) or exits (`SLPOUT`) sleep mode asynchronously.
    pub async fn set_sleep_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        sleep: bool,
        delay: &mut D,
    ) -> Result<()> {
        self.remaining_bytes = 0;
        if sleep {
            self.bus
                .write_command(cmd::SLPIN, &[])
                .await
                .map_err(bus_status)?;
            delay.delay_ms(SLPIN_WAIT_MS).await;
        } else {
            self.bus
                .write_command(cmd::SLPOUT, &[])
                .await
                .map_err(bus_status)?;
            delay.delay_ms(SLPOUT_WAIT_MS).await;
        }
        Ok(())
    }

    /// Updates display colour inversion (`INVON` / `INVOFF`) asynchronously.
    pub async fn set_inversion_async(&mut self, invert: bool) -> Result<()> {
        self.remaining_bytes = 0;
        let opcode = if invert { cmd::INVON } else { cmd::INVOFF };
        self.bus
            .write_command(opcode, &[])
            .await
            .map_err(bus_status)?;
        self.config.invert = invert;
        Ok(())
    }

    /// Updates logical rotation and writes `MADCTL` asynchronously.
    pub async fn set_rotation_async(&mut self, rotation: Rotation) -> Result<()> {
        self.remaining_bytes = 0;
        let next = self.config.with_rotation(rotation);
        self.bus
            .write_command(cmd::MADCTL, &[next.madctl()])
            .await
            .map_err(bus_status)?;
        self.config = next;
        Ok(())
    }

    /// Sends a raw controller command and optional parameters asynchronously.
    pub async fn write_command_async(&mut self, command: u8, data: &[u8]) -> Result<()> {
        self.remaining_bytes = 0;
        self.bus
            .write_command(command, data)
            .await
            .map_err(bus_status)
    }

    /// Selects the destination address window and enters `RAMWR` mode asynchronously.
    pub async fn set_window_async(&mut self, window: Window) -> Result<()> {
        let (caset, raset, total_bytes) = self.compute_window(window)?;
        self.remaining_bytes = 0;

        self.bus
            .write_command(cmd::CASET, &caset)
            .await
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::RASET, &raset)
            .await
            .map_err(bus_status)?;
        self.bus
            .write_command(cmd::RAMWR, &[])
            .await
            .map_err(bus_status)?;

        self.remaining_bytes = total_bytes;
        Ok(())
    }

    /// Streams pre-encoded `Rgb565Be` pixel bytes into the active window asynchronously (suitable
    /// for DMA ping-pong row transfers).
    #[inline]
    pub async fn write_pixels_async(&mut self, pixels: &[u8]) -> Result<()> {
        if pixels.is_empty() {
            return Ok(());
        }
        self.check_pixels(pixels)?;
        if let Err(err) = self.bus.write_data(pixels).await {
            self.remaining_bytes = 0;
            return Err(bus_status(err));
        }
        self.remaining_bytes -= pixels.len();
        Ok(())
    }

    /// Fills `window` with one pre-encoded big-endian RGB565 pixel asynchronously using a
    /// [`FILL_CHUNK_BYTES`]-byte stack buffer.
    pub async fn fill_color_async(&mut self, window: Window, rgb565_be: [u8; 2]) -> Result<()> {
        let mut chunk = [0u8; FILL_CHUNK_BYTES];
        self.fill_color_with_buf_async(window, rgb565_be, &mut chunk)
            .await
    }

    /// Fills `window` with one pre-encoded big-endian RGB565 pixel asynchronously using a
    /// caller-supplied scratch buffer (such as a DMA-capable buffer).
    pub async fn fill_color_with_buf_async(
        &mut self,
        window: Window,
        rgb565_be: [u8; 2],
        scratch: &mut [u8],
    ) -> Result<()> {
        let usable = scratch.len() & !1;
        if usable == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.set_window_async(window).await?;
        let buf = &mut scratch[..usable];
        let initial = self.remaining_bytes.min(usable);
        fill_rgb565_pattern(&mut buf[..initial], rgb565_be);
        while self.remaining_bytes > 0 {
            let n = self.remaining_bytes.min(usable);
            self.write_pixels_async(&buf[..n]).await?;
        }
        Ok(())
    }

    /// Async twin of [`blit_window_strided_buffered`](Self::blit_window_strided_buffered): packs
    /// multiple narrow dirty rows into `scratch` (for example a DMA buffer) to cut SPI/DMA
    /// transactions per dirty sub-rectangle.
    pub async fn blit_window_strided_buffered_async(
        &mut self,
        window: Window,
        framebuffer: &[u8],
        src_stride_bytes: usize,
        scratch: &mut [u8],
    ) -> Result<()> {
        let layout = self.validate_strided_blit(window, framebuffer.len(), src_stride_bytes)?;
        self.set_window_async(window).await?;
        if layout.contiguous {
            let start = layout.first_row * layout.stride;
            let total = layout.rows * layout.row_bytes;
            return self
                .write_pixels_async(&framebuffer[start..start + total])
                .await;
        }
        let rows_per_batch = scratch.len() / layout.row_bytes;
        if rows_per_batch <= 1 {
            for r in 0..layout.rows {
                let start = (layout.first_row + r) * layout.stride + layout.x_byte_off;
                self.write_pixels_async(&framebuffer[start..start + layout.row_bytes])
                    .await?;
            }
            return Ok(());
        }
        let mut r = 0;
        while r < layout.rows {
            let batch = (layout.rows - r).min(rows_per_batch);
            let mut off = 0;
            for i in 0..batch {
                let start = (layout.first_row + r + i) * layout.stride + layout.x_byte_off;
                let end = off + layout.row_bytes;
                scratch[off..end].copy_from_slice(&framebuffer[start..start + layout.row_bytes]);
                off = end;
            }
            self.write_pixels_async(&scratch[..off]).await?;
            r += batch;
        }
        Ok(())
    }

    /// Async twin of [`blit_window_strided`](Self::blit_window_strided): streams only the dirty
    /// sub-rectangle `window` directly from a strided `Rgb565Be` `framebuffer` with zero bounce
    /// buffer and zero allocation.
    pub async fn blit_window_strided_async(
        &mut self,
        window: Window,
        framebuffer: &[u8],
        src_stride_bytes: usize,
    ) -> Result<()> {
        let layout = self.validate_strided_blit(window, framebuffer.len(), src_stride_bytes)?;
        self.set_window_async(window).await?;
        if layout.contiguous {
            let start = layout.first_row * layout.stride;
            let total = layout.rows * layout.row_bytes;
            return self
                .write_pixels_async(&framebuffer[start..start + total])
                .await;
        }
        for r in 0..layout.rows {
            let start = (layout.first_row + r) * layout.stride + layout.x_byte_off;
            self.write_pixels_async(&framebuffer[start..start + layout.row_bytes])
                .await?;
        }
        Ok(())
    }
}

/// Fills an even-length slice with repeated 2-byte `rgb565_be` pixels, writing 4 bytes (2 pixels)
/// per iteration on 32-bit MCUs.
#[inline]
fn fill_rgb565_pattern(buf: &mut [u8], rgb565_be: [u8; 2]) {
    let quad = [rgb565_be[0], rgb565_be[1], rgb565_be[0], rgb565_be[1]];
    let (chunks, rem) = buf.as_chunks_mut::<4>();
    for slot in chunks {
        *slot = quad;
    }
    if rem.len() == 2 {
        rem.copy_from_slice(&rgb565_be);
    }
}

fn bus_status<E: HalError>(err: E) -> Status {
    status_of(err.kind())
}

fn pin_status<E: lemnos_hal::digital::Error>(err: E) -> Status {
    status_of(ErrorKind::from_digital(err.kind()))
}
