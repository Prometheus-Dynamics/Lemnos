//! The `display/1` contract: a rectangular pixel display accepting raw pixels in its native wire
//! format into a caller-selected address window.
//!
//! A display driver carries pixel bytes straight to the panel without converting formats, drawing
//! shapes or rendering text. Callers query [`Display::info`] for the active geometry and native
//! [`PixelFormat`], select a destination rectangle with [`Display::set_window`], and stream pixel
//! bytes into that window with one or more [`Display::write_pixels`] calls.

#![no_std]
#![forbid(unsafe_code)]

pub mod bands;
pub mod flush_budget;
pub mod timing;

pub use bands::{BandPlanError, DirtyBand, DirtyBandIter, DirtyRectBandPlanner};
pub use flush_budget::{BandFlushPlanSummary, DisplayFlushBudget, FlushBudgetError, FlushVerdict};
pub use timing::{
    DisplayBusKind, DisplayTimingError, DisplayTimingInfo, DisplayTimingMetrics,
    DisplayTimingProfile, PanelBusValidator,
};

use lemnos_core::{Decode, Encode, Reader, Shape, Writer, contract};

pub use lemnos_core::{Result, Status};

/// Native pixel encoding expected by [`Display::write_pixels`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum PixelFormat {
    /// 16-bit RGB565, big-endian (most significant byte first on the wire).
    #[default]
    Rgb565Be = 0,
    /// 16-bit RGB565, little-endian (least significant byte first in memory).
    Rgb565Le = 1,
    /// 24-bit RGB888, three bytes per pixel (`R, G, B`).
    Rgb888 = 2,
}

impl PixelFormat {
    /// Bytes occupied by one pixel in this format.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb565Be | Self::Rgb565Le => 2,
            Self::Rgb888 => 3,
        }
    }
}

impl Encode for PixelFormat {
    const SHAPE: Shape = Shape::U8;

    fn encode(&self, out: &mut Writer<'_>) -> Result<()> {
        (*self as u8).encode(out)
    }
}

impl Decode<'_> for PixelFormat {
    fn decode(from: &mut Reader<'_>) -> Result<Self> {
        match u8::decode(from)? {
            0 => Ok(Self::Rgb565Be),
            1 => Ok(Self::Rgb565Le),
            2 => Ok(Self::Rgb888),
            _ => Err(Status::INVALID_ARGUMENT),
        }
    }
}

/// Active geometry and native pixel format of a display panel.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DisplayInfo {
    /// Active width in pixels, in the display's current orientation.
    pub width: u16,
    /// Active height in pixels, in the display's current orientation.
    pub height: u16,
    /// Native pixel format expected by [`Display::write_pixels`].
    pub format: PixelFormat,
}

impl DisplayInfo {
    /// Total bytes in one full frame, or `None` on arithmetic overflow.
    pub const fn checked_frame_bytes(self) -> Option<usize> {
        Window::full(self.width, self.height).checked_pixel_bytes(self.format)
    }
}

/// An axis-aligned destination rectangle on the display (`x..x + width`, `y..y + height`).
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Window {
    /// Leftmost column in logical display coordinates.
    pub x: u16,
    /// Topmost row in logical display coordinates.
    pub y: u16,
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

impl Window {
    /// A rectangle at `(x, y)` of size `width` by `height`.
    pub const fn new(x: u16, y: u16, width: u16, height: u16) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// The full display rectangle starting at `(0, 0)`.
    pub const fn full(width: u16, height: u16) -> Self {
        Self::new(0, 0, width, height)
    }

    /// Whether the rectangle covers zero pixels.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Whether the rectangle is non-empty and fits within `display_width` by `display_height`,
    /// using overflow-checked arithmetic.
    pub const fn fits_in(self, display_width: u16, display_height: u16) -> bool {
        if self.is_empty() {
            return false;
        }
        let Some(right) = self.x.checked_add(self.width) else {
            return false;
        };
        let Some(bottom) = self.y.checked_add(self.height) else {
            return false;
        };
        right <= display_width && bottom <= display_height
    }

    /// Inclusive `(x_end, y_end)` coordinates of the bottom-right pixel, or `None` if empty or
    /// overflowing `u16`.
    pub const fn end_inclusive(self) -> Option<(u16, u16)> {
        if self.is_empty() {
            return None;
        }
        let Some(x_end) = self.x.checked_add(self.width - 1) else {
            return None;
        };
        let Some(y_end) = self.y.checked_add(self.height - 1) else {
            return None;
        };
        Some((x_end, y_end))
    }

    /// Total pixel bytes needed to fill this window in `format`, or `None` on overflow.
    pub const fn checked_pixel_bytes(self, format: PixelFormat) -> Option<usize> {
        let Some(pixels) = (self.width as usize).checked_mul(self.height as usize) else {
            return None;
        };
        pixels.checked_mul(format.bytes_per_pixel())
    }
}

#[contract("display", version = 1, kind = "other")]
pub trait Display {
    /// Active geometry and native pixel format of the display.
    #[method(1)]
    fn info(&mut self) -> Result<DisplayInfo>;

    /// Selects the destination address window for subsequent [`write_pixels`](Self::write_pixels)
    /// calls and prepares the panel to receive pixel data.
    ///
    /// Returns `INVALID_ARGUMENT` if the window is empty or extends outside the display.
    #[method(2)]
    fn set_window(&mut self, window: Window) -> Result<()>;

    /// Writes encoded pixels in the display's native [`PixelFormat`] into the active window.
    ///
    /// Callers may stream a window across multiple calls (for example one row at a time) without
    /// allocating a full framebuffer. Returns `INVALID_ARGUMENT` if no window is active, if
    /// `pixels.len()` is not a multiple of the pixel size, or if the write would exceed the active
    /// window.
    #[method(3)]
    fn write_pixels(&mut self, pixels: &[u8]) -> Result<()>;
}
