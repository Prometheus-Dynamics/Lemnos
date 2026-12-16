//! Display panel clock, blanking, and scanout bandwidth math for bare-metal targets.
//!
//! Computes total raster geometry, refresh rate, horizontal and vertical blanking durations,
//! frame period, and continuous/peak scanout bandwidth from a panel's timing profile using
//! integer arithmetic only. Avoids 64-bit division helpers (`__udivdi3`, `__umoddi3`),
//! variable 64-bit shifts, floating-point math, `core::fmt`, and heap allocation so every
//! calculation works in `const` contexts and on 32-bit microcontrollers.

/// Divides a `u64` by a `u16` using four 16-bit chunks of `u32` division.
///
/// Avoids 64-bit division helpers and variable 64-bit shifts on 32-bit targets.
/// Returns `0` when `d == 0`.
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    if d == 0 {
        return 0;
    }
    let d32 = d as u32;
    let c3 = ((n >> 48) & 0xFFFF) as u32;
    let c2 = ((n >> 32) & 0xFFFF) as u32;
    let c1 = ((n >> 16) & 0xFFFF) as u32;
    let c0 = (n & 0xFFFF) as u32;

    let q3 = c3 / d32;
    let r3 = c3 % d32;

    let num2 = (r3 << 16) | c2;
    let q2 = num2 / d32;
    let r2 = num2 % d32;

    let num1 = (r2 << 16) | c1;
    let q1 = num1 / d32;
    let r1 = num1 % d32;

    let num0 = (r1 << 16) | c0;
    let q0 = num0 / d32;

    ((q3 as u64) << 48) | ((q2 as u64) << 32) | ((q1 as u64) << 16) | (q0 as u64)
}

/// Divides a `u64` by a `u32` without emitting 64-bit division helpers or variable 64-bit shifts.
///
/// Uses native `u32` division when `n <= u32::MAX`, 16-bit chunked division when
/// `d <= u16::MAX`, and restoring binary division with constant shifts otherwise.
/// Returns `0` when `d == 0`.
const fn div_u64_by_u32(n: u64, d: u32) -> u64 {
    if d == 0 {
        return 0;
    }
    if n <= u32::MAX as u64 {
        return ((n as u32) / d) as u64;
    }
    if d <= u16::MAX as u32 {
        return div_u64_by_u16(n, d as u16);
    }

    let d64 = d as u64;
    let mut q = 0u64;
    let mut r = 0u64;
    let mut hi = (n >> 32) as u32;
    let mut lo = n as u32;
    let mut i = 0u32;
    while i < 32 {
        r = (r << 1) | ((hi >> 31) as u64);
        hi <<= 1;
        q <<= 1;
        if r >= d64 {
            r -= d64;
            q |= 1;
        }
        i += 1;
    }
    i = 0;
    while i < 32 {
        r = (r << 1) | ((lo >> 31) as u64);
        lo <<= 1;
        q <<= 1;
        if r >= d64 {
            r -= d64;
            q |= 1;
        }
        i += 1;
    }
    q
}

/// Divides `n` by `d`, rounding to the nearest integer (half-up).
const fn div_u64_by_u32_round(n: u64, d: u32) -> u64 {
    div_u64_by_u32(n.saturating_add((d as u64) >> 1), d)
}

/// Divides `n` by `d`, rounding up to the next integer.
const fn div_u64_by_u32_ceil(n: u64, d: u32) -> u64 {
    div_u64_by_u32(n.saturating_add((d as u64).saturating_sub(1)), d)
}

/// Clamps a `u64` value into `u32::MAX`.
const fn clamp_u64_to_u32(v: u64) -> u32 {
    if v > u32::MAX as u64 {
        u32::MAX
    } else {
        v as u32
    }
}

/// Electrical bus kind carrying pixels to a display panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum DisplayBusKind {
    /// MIPI DSI video-mode panel bus.
    #[default]
    MipiDsi = 0,
    /// Parallel RGB panel bus with horizontal and vertical sync signals.
    RgbParallel = 1,
    /// Serial Peripheral Interface (SPI) panel bus.
    Spi = 2,
}

/// Panel geometry, blanking porches, pixel or bus clock, and color depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayTimingProfile {
    /// Electrical bus carrying pixel data to the panel.
    pub bus: DisplayBusKind,
    /// Active width in pixels.
    pub width: u16,
    /// Active height in lines.
    pub height: u16,
    /// Horizontal back porch in pixel clocks.
    pub hbp: u16,
    /// Horizontal front porch in pixel clocks.
    pub hfp: u16,
    /// Horizontal sync pulse width in pixel clocks.
    pub hsync: u16,
    /// Vertical back porch in lines.
    pub vbp: u16,
    /// Vertical front porch in lines.
    pub vfp: u16,
    /// Vertical sync pulse width in lines.
    pub vsync: u16,
    /// Pixel clock in kHz for `MipiDsi` and `RgbParallel`; SPI SCLK in kHz for `Spi`.
    pub pclk_khz: u32,
    /// Bits per pixel (`8`, `16`, `18`, or `24`).
    pub bpp: u8,
}

/// Timing and scanout bandwidth metrics derived from a [`DisplayTimingProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayTimingMetrics {
    /// Total pixels per line (`width + hbp + hfp + hsync`; equals `width` for SPI).
    pub htotal: u32,
    /// Total lines per frame (`height + vbp + vfp + vsync`; equals `height` for SPI).
    pub vtotal: u32,
    /// Refresh rate in millihertz (e.g. `60_000` is `60.000 Hz`), rounded to the nearest integer.
    pub refresh_mhz: u32,
    /// Horizontal blanking duration in microseconds, rounded to the nearest integer (`0` for SPI).
    pub hblank_us: u32,
    /// Vertical blanking duration in microseconds, rounded to the nearest integer (`0` for SPI).
    pub vblank_us: u32,
    /// Full frame duration in microseconds (rounded to nearest for video, ceiling for SPI).
    pub frame_period_us: u32,
    /// Continuous framebuffer scanout bandwidth in kB/s (1000 B/s), rounded up so checks fail closed.
    pub scanout_kb_s: u32,
    /// Active-line burst bandwidth in kB/s (1000 B/s), rounded up (equals `scanout_kb_s` for SPI).
    pub peak_scanout_kb_s: u32,
}

/// Validation failure from [`DisplayTimingProfile`] or [`PanelBusValidator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayTimingError {
    /// Active width or height is zero.
    ZeroGeometry,
    /// Pixel or SPI clock frequency is zero.
    ZeroClock,
    /// Bits per pixel is not one of `8`, `16`, `18`, or `24`.
    UnsupportedBpp(u8),
    /// Frame pixel count (video) or frame bit count (SPI) exceeds `u32::MAX`.
    GeometryOverflow,
    /// Pixel or SPI clock exceeds the host controller's clock ceiling.
    PclkExceedsMax { pclk_khz: u32, max_pclk_khz: u32 },
    /// Continuous scanout bandwidth exceeds the host bus budget.
    ScanoutExceedsMax {
        scanout_kb_s: u32,
        max_scanout_kb_s: u32,
    },
    /// Vertical blanking duration is shorter than the host requires.
    VblankBelowRequired {
        vblank_us: u32,
        required_vblank_us: u32,
    },
}

impl DisplayTimingProfile {
    /// All-zero profile representing an unconfigured panel.
    ///
    /// Calling [`compute`](Self::compute) or [`PanelBusValidator::validate`] on `ZERO`
    /// fails closed with [`DisplayTimingError::ZeroGeometry`].
    pub const ZERO: Self = Self {
        bus: DisplayBusKind::MipiDsi,
        width: 0,
        height: 0,
        hbp: 0,
        hfp: 0,
        hsync: 0,
        vbp: 0,
        vfp: 0,
        vsync: 0,
        pclk_khz: 0,
        bpp: 0,
    };

    /// Builds a video-mode timing profile with explicit horizontal and vertical blanking porches.
    #[allow(clippy::too_many_arguments)]
    pub const fn video(
        bus: DisplayBusKind,
        width: u16,
        height: u16,
        hbp: u16,
        hfp: u16,
        hsync: u16,
        vbp: u16,
        vfp: u16,
        vsync: u16,
        pclk_khz: u32,
        bpp: u8,
    ) -> Self {
        Self {
            bus,
            width,
            height,
            hbp,
            hfp,
            hsync,
            vbp,
            vfp,
            vsync,
            pclk_khz,
            bpp,
        }
    }

    /// Builds an SPI panel timing profile with zero blanking and SCLK given in MHz.
    pub const fn spi(width: u16, height: u16, spi_clock_mhz: u32, bpp: u8) -> Self {
        Self {
            bus: DisplayBusKind::Spi,
            width,
            height,
            hbp: 0,
            hfp: 0,
            hsync: 0,
            vbp: 0,
            vfp: 0,
            vsync: 0,
            pclk_khz: spi_clock_mhz.saturating_mul(1_000),
            bpp,
        }
    }

    /// Computes timing and scanout bandwidth metrics for this panel profile.
    pub const fn compute(&self) -> core::result::Result<DisplayTimingMetrics, DisplayTimingError> {
        if self.width == 0 || self.height == 0 {
            return Err(DisplayTimingError::ZeroGeometry);
        }
        if self.pclk_khz == 0 {
            return Err(DisplayTimingError::ZeroClock);
        }
        if !matches!(self.bpp, 8 | 16 | 18 | 24) {
            return Err(DisplayTimingError::UnsupportedBpp(self.bpp));
        }

        match self.bus {
            DisplayBusKind::MipiDsi | DisplayBusKind::RgbParallel => {
                let hblank_px = (self.hbp as u32) + (self.hfp as u32) + (self.hsync as u32);
                let vblank_lines = (self.vbp as u32) + (self.vfp as u32) + (self.vsync as u32);
                let htotal = (self.width as u32) + hblank_px;
                let vtotal = (self.height as u32) + vblank_lines;
                let total_px = (htotal as u64) * (vtotal as u64);
                if total_px == 0 || total_px > u32::MAX as u64 {
                    return Err(DisplayTimingError::GeometryOverflow);
                }
                let total_px_u32 = total_px as u32;

                let refresh_mhz = clamp_u64_to_u32(div_u64_by_u32_round(
                    (self.pclk_khz as u64).saturating_mul(1_000_000),
                    total_px_u32,
                ));
                let hblank_us = clamp_u64_to_u32(div_u64_by_u32_round(
                    (hblank_px as u64).saturating_mul(1_000),
                    self.pclk_khz,
                ));
                let vblank_us = clamp_u64_to_u32(div_u64_by_u32_round(
                    (vblank_lines as u64)
                        .saturating_mul(htotal as u64)
                        .saturating_mul(1_000),
                    self.pclk_khz,
                ));
                let frame_period_us = clamp_u64_to_u32(div_u64_by_u32_round(
                    total_px.saturating_mul(1_000),
                    self.pclk_khz,
                ));

                // Continuous scanout kB/s = ceil((active_px * bpp * pclk_khz) / (8 * total_px)).
                // Uses the integer identity ceil(ceil(A / B) / 8) == ceil(A / (8 * B)) so the
                // divisor stays within u32.
                let active_px = (self.width as u64) * (self.height as u64);
                let num_bits = active_px
                    .saturating_mul(self.bpp as u64)
                    .saturating_mul(self.pclk_khz as u64);
                let bits_per_ms = div_u64_by_u32_ceil(num_bits, total_px_u32);
                let scanout_kb_s = clamp_u64_to_u32(bits_per_ms.saturating_add(7) >> 3);
                let peak_scanout_kb_s =
                    clamp_u64_to_u32(((self.pclk_khz as u64) * (self.bpp as u64) + 7) >> 3);

                Ok(DisplayTimingMetrics {
                    htotal,
                    vtotal,
                    refresh_mhz,
                    hblank_us,
                    vblank_us,
                    frame_period_us,
                    scanout_kb_s,
                    peak_scanout_kb_s,
                })
            }
            DisplayBusKind::Spi => {
                let htotal = self.width as u32;
                let vtotal = self.height as u32;
                let frame_bits = (self.width as u64) * (self.height as u64) * (self.bpp as u64);
                if frame_bits == 0 || frame_bits > u32::MAX as u64 {
                    return Err(DisplayTimingError::GeometryOverflow);
                }
                let frame_bits_u32 = frame_bits as u32;

                let refresh_mhz = clamp_u64_to_u32(div_u64_by_u32_round(
                    (self.pclk_khz as u64).saturating_mul(1_000_000),
                    frame_bits_u32,
                ));
                let frame_period_us = clamp_u64_to_u32(div_u64_by_u32_ceil(
                    frame_bits.saturating_mul(1_000),
                    self.pclk_khz,
                ));
                let scanout_kb_s = clamp_u64_to_u32(((self.pclk_khz as u64) + 7) >> 3);

                Ok(DisplayTimingMetrics {
                    htotal,
                    vtotal,
                    refresh_mhz,
                    hblank_us: 0,
                    vblank_us: 0,
                    frame_period_us,
                    scanout_kb_s,
                    peak_scanout_kb_s: scanout_kb_s,
                })
            }
        }
    }

    /// Computes refresh rate in millihertz.
    pub const fn refresh_mhz(&self) -> core::result::Result<u32, DisplayTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.refresh_mhz),
            Err(e) => Err(e),
        }
    }

    /// Computes horizontal blanking duration in microseconds.
    pub const fn hblank_us(&self) -> core::result::Result<u32, DisplayTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.hblank_us),
            Err(e) => Err(e),
        }
    }

    /// Computes vertical blanking duration in microseconds.
    pub const fn vblank_us(&self) -> core::result::Result<u32, DisplayTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.vblank_us),
            Err(e) => Err(e),
        }
    }

    /// Computes full frame duration in microseconds.
    pub const fn frame_period_us(&self) -> core::result::Result<u32, DisplayTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.frame_period_us),
            Err(e) => Err(e),
        }
    }

    /// Computes continuous framebuffer scanout bandwidth in kB/s (rounded up).
    pub const fn scanout_kb_s(&self) -> core::result::Result<u32, DisplayTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.scanout_kb_s),
            Err(e) => Err(e),
        }
    }
}

/// Checks a [`DisplayTimingProfile`] against a host display controller's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PanelBusValidator {
    /// Maximum sustained framebuffer scanout bandwidth in kB/s (1000 B/s).
    pub max_scanout_kb_s: u32,
    /// Maximum pixel or SPI clock in kHz.
    pub max_pclk_khz: u32,
    /// Required vertical blanking duration in microseconds.
    pub required_vblank_us: u32,
}

impl PanelBusValidator {
    /// Creates a validator for a host controller's scanout ceiling, clock ceiling, and vblank floor.
    pub const fn new(max_scanout_kb_s: u32, max_pclk_khz: u32, required_vblank_us: u32) -> Self {
        Self {
            max_scanout_kb_s,
            max_pclk_khz,
            required_vblank_us,
        }
    }

    /// Validates `profile` against this controller's limits and returns its computed metrics.
    pub const fn validate(
        &self,
        profile: &DisplayTimingProfile,
    ) -> core::result::Result<DisplayTimingMetrics, DisplayTimingError> {
        let metrics = match profile.compute() {
            Ok(m) => m,
            Err(e) => return Err(e),
        };
        if self.max_pclk_khz == 0 || profile.pclk_khz > self.max_pclk_khz {
            return Err(DisplayTimingError::PclkExceedsMax {
                pclk_khz: profile.pclk_khz,
                max_pclk_khz: self.max_pclk_khz,
            });
        }
        if self.max_scanout_kb_s == 0 || metrics.scanout_kb_s > self.max_scanout_kb_s {
            return Err(DisplayTimingError::ScanoutExceedsMax {
                scanout_kb_s: metrics.scanout_kb_s,
                max_scanout_kb_s: self.max_scanout_kb_s,
            });
        }
        if metrics.vblank_us < self.required_vblank_us {
            return Err(DisplayTimingError::VblankBelowRequired {
                vblank_us: metrics.vblank_us,
                required_vblank_us: self.required_vblank_us,
            });
        }
        Ok(metrics)
    }
}

/// Generic `#![no_std]` timing query trait for display panel drivers.
///
/// Returns the live [`DisplayTimingProfile`] reflecting the panel's active bus type,
/// geometry, orientation, pixel depth, and clock, or [`DisplayTimingProfile::ZERO`]
/// when unconfigured.
pub trait DisplayTimingInfo {
    /// Returns the active [`DisplayTimingProfile`].
    fn display_timing(&self) -> DisplayTimingProfile;

    /// Computes derived [`DisplayTimingMetrics`] for the active [`DisplayTimingProfile`].
    fn timing_metrics(&self) -> core::result::Result<DisplayTimingMetrics, DisplayTimingError> {
        self.display_timing().compute()
    }

    /// Validates the active [`DisplayTimingProfile`] against `validator`.
    fn validate_bus(
        &self,
        validator: &PanelBusValidator,
    ) -> core::result::Result<DisplayTimingMetrics, DisplayTimingError> {
        validator.validate(&self.display_timing())
    }
}

impl<T: DisplayTimingInfo + ?Sized> DisplayTimingInfo for &T {
    fn display_timing(&self) -> DisplayTimingProfile {
        (**self).display_timing()
    }
}

impl<T: DisplayTimingInfo + ?Sized> DisplayTimingInfo for &mut T {
    fn display_timing(&self) -> DisplayTimingProfile {
        (**self).display_timing()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RGB565_800X480_60: DisplayTimingProfile = DisplayTimingProfile::video(
        DisplayBusKind::RgbParallel,
        800,
        480,
        40,
        40,
        48,
        32,
        13,
        3,
        29_400,
        16,
    );

    const MIPI_DSI_720X1280_60: DisplayTimingProfile = DisplayTimingProfile::video(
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

    const SPI_ST7789_240X320_80MHZ: DisplayTimingProfile =
        DisplayTimingProfile::spi(240, 320, 80, 16);

    const SPI_ST7789_240X320_40MHZ: DisplayTimingProfile =
        DisplayTimingProfile::spi(240, 320, 40, 16);

    #[test]
    fn rgb565_800x480_60_timings() {
        const METRICS: DisplayTimingMetrics = match RGB565_800X480_60.compute() {
            Ok(m) => m,
            Err(_) => panic!("RGB565 800x480@60 must compute in const"),
        };
        assert_eq!(METRICS.htotal, 928);
        assert_eq!(METRICS.vtotal, 528);
        assert_eq!(METRICS.refresh_mhz, 60_002);
        assert_eq!(METRICS.hblank_us, 4);
        assert_eq!(METRICS.vblank_us, 1_515);
        assert_eq!(METRICS.frame_period_us, 16_666);
        assert_eq!(METRICS.scanout_kb_s, 46_082);
        assert_eq!(METRICS.peak_scanout_kb_s, 58_800);

        assert_eq!(RGB565_800X480_60.refresh_mhz(), Ok(60_002));
        assert_eq!(RGB565_800X480_60.hblank_us(), Ok(4));
        assert_eq!(RGB565_800X480_60.vblank_us(), Ok(1_515));
        assert_eq!(RGB565_800X480_60.frame_period_us(), Ok(16_666));
        assert_eq!(RGB565_800X480_60.scanout_kb_s(), Ok(46_082));
    }

    #[test]
    fn mipi_dsi_720x1280_60_timings() {
        const METRICS: DisplayTimingMetrics = match MIPI_DSI_720X1280_60.compute() {
            Ok(m) => m,
            Err(_) => panic!("MIPI-DSI 720x1280@60 must compute in const"),
        };
        assert_eq!(METRICS.htotal, 820);
        assert_eq!(METRICS.vtotal, 1_316);
        assert_eq!(METRICS.refresh_mhz, 59_889);
        assert_eq!(METRICS.hblank_us, 2);
        assert_eq!(METRICS.vblank_us, 457);
        assert_eq!(METRICS.frame_period_us, 16_698);
        assert_eq!(METRICS.scanout_kb_s, 165_581);
        assert_eq!(METRICS.peak_scanout_kb_s, 193_881);

        assert_eq!(MIPI_DSI_720X1280_60.refresh_mhz(), Ok(59_889));
        assert_eq!(MIPI_DSI_720X1280_60.hblank_us(), Ok(2));
        assert_eq!(MIPI_DSI_720X1280_60.vblank_us(), Ok(457));
        assert_eq!(MIPI_DSI_720X1280_60.frame_period_us(), Ok(16_698));
        assert_eq!(MIPI_DSI_720X1280_60.scanout_kb_s(), Ok(165_581));
    }

    #[test]
    fn spi_st7789_240x320_80mhz_and_40mhz_timings() {
        const M80: DisplayTimingMetrics = match SPI_ST7789_240X320_80MHZ.compute() {
            Ok(m) => m,
            Err(_) => panic!("SPI 240x320@80MHz must compute in const"),
        };
        assert_eq!(M80.htotal, 240);
        assert_eq!(M80.vtotal, 320);
        assert_eq!(M80.refresh_mhz, 65_104);
        assert_eq!(M80.hblank_us, 0);
        assert_eq!(M80.vblank_us, 0);
        assert_eq!(M80.frame_period_us, 15_360);
        assert_eq!(M80.scanout_kb_s, 10_000);
        assert_eq!(M80.peak_scanout_kb_s, 10_000);

        let m40 = SPI_ST7789_240X320_40MHZ.compute().unwrap();
        assert_eq!(m40.htotal, 240);
        assert_eq!(m40.vtotal, 320);
        assert_eq!(m40.refresh_mhz, 32_552);
        assert_eq!(m40.hblank_us, 0);
        assert_eq!(m40.vblank_us, 0);
        assert_eq!(m40.frame_period_us, 30_720);
        assert_eq!(m40.scanout_kb_s, 5_000);
        assert_eq!(m40.peak_scanout_kb_s, 5_000);

        // Non-multiple-of-8 SPI clock rounds scanout up and frame period up.
        let spi_odd = DisplayTimingProfile::video(
            DisplayBusKind::Spi,
            240,
            320,
            0,
            0,
            0,
            0,
            0,
            0,
            10_001,
            16,
        );
        let m_odd = spi_odd.compute().unwrap();
        assert_eq!(m_odd.scanout_kb_s, 1_251);
        assert_eq!(m_odd.peak_scanout_kb_s, 1_251);
        assert_eq!(m_odd.frame_period_us, 122_868);
    }

    #[test]
    fn rejects_every_error_variant() {
        // ZeroGeometry (width == 0, height == 0, and ZERO profile)
        assert_eq!(
            DisplayTimingProfile::ZERO.compute(),
            Err(DisplayTimingError::ZeroGeometry)
        );
        assert_eq!(
            DisplayTimingProfile {
                width: 0,
                ..RGB565_800X480_60
            }
            .compute(),
            Err(DisplayTimingError::ZeroGeometry)
        );
        assert_eq!(
            DisplayTimingProfile {
                height: 0,
                ..RGB565_800X480_60
            }
            .compute(),
            Err(DisplayTimingError::ZeroGeometry)
        );
        assert_eq!(
            DisplayTimingProfile::spi(0, 320, 80, 16).compute(),
            Err(DisplayTimingError::ZeroGeometry)
        );

        // ZeroClock
        assert_eq!(
            DisplayTimingProfile {
                pclk_khz: 0,
                ..RGB565_800X480_60
            }
            .compute(),
            Err(DisplayTimingError::ZeroClock)
        );
        assert_eq!(
            DisplayTimingProfile::spi(240, 320, 0, 16).compute(),
            Err(DisplayTimingError::ZeroClock)
        );

        // UnsupportedBpp
        for bad_bpp in [0, 1, 4, 12, 15, 32] {
            assert_eq!(
                DisplayTimingProfile {
                    bpp: bad_bpp,
                    ..RGB565_800X480_60
                }
                .compute(),
                Err(DisplayTimingError::UnsupportedBpp(bad_bpp))
            );
        }
        for good_bpp in [8, 16, 18, 24] {
            assert!(
                DisplayTimingProfile {
                    bpp: good_bpp,
                    ..RGB565_800X480_60
                }
                .compute()
                .is_ok()
            );
            assert!(
                DisplayTimingProfile::spi(240, 320, 80, good_bpp)
                    .compute()
                    .is_ok()
            );
        }

        // GeometryOverflow (video total_px > u32::MAX and SPI frame_bits > u32::MAX)
        assert_eq!(
            DisplayTimingProfile::video(
                DisplayBusKind::MipiDsi,
                u16::MAX,
                u16::MAX,
                1,
                0,
                0,
                1,
                0,
                0,
                100_000,
                24,
            )
            .compute(),
            Err(DisplayTimingError::GeometryOverflow)
        );
        assert_eq!(
            DisplayTimingProfile::spi(u16::MAX, u16::MAX, 80, 16).compute(),
            Err(DisplayTimingError::GeometryOverflow)
        );

        // PclkExceedsMax (exceeds ceiling and zero ceiling)
        let slow_pclk = PanelBusValidator::new(500_000, 29_399, 0);
        assert_eq!(
            slow_pclk.validate(&RGB565_800X480_60),
            Err(DisplayTimingError::PclkExceedsMax {
                pclk_khz: 29_400,
                max_pclk_khz: 29_399,
            })
        );
        let zero_pclk = PanelBusValidator::new(500_000, 0, 0);
        assert_eq!(
            zero_pclk.validate(&RGB565_800X480_60),
            Err(DisplayTimingError::PclkExceedsMax {
                pclk_khz: 29_400,
                max_pclk_khz: 0,
            })
        );

        // ScanoutExceedsMax (exceeds ceiling and zero ceiling)
        let slow_scanout = PanelBusValidator::new(46_081, 100_000, 0);
        assert_eq!(
            slow_scanout.validate(&RGB565_800X480_60),
            Err(DisplayTimingError::ScanoutExceedsMax {
                scanout_kb_s: 46_082,
                max_scanout_kb_s: 46_081,
            })
        );
        let zero_scanout = PanelBusValidator::new(0, 100_000, 0);
        assert_eq!(
            zero_scanout.validate(&RGB565_800X480_60),
            Err(DisplayTimingError::ScanoutExceedsMax {
                scanout_kb_s: 46_082,
                max_scanout_kb_s: 0,
            })
        );

        // VblankBelowRequired (video panel and SPI panel with non-zero floor)
        let strict_vblank = PanelBusValidator::new(500_000, 100_000, 1_516);
        assert_eq!(
            strict_vblank.validate(&RGB565_800X480_60),
            Err(DisplayTimingError::VblankBelowRequired {
                vblank_us: 1_515,
                required_vblank_us: 1_516,
            })
        );
        let spi_with_vblank_floor = PanelBusValidator::new(10_000, 80_000, 1);
        assert_eq!(
            spi_with_vblank_floor.validate(&SPI_ST7789_240X320_80MHZ),
            Err(DisplayTimingError::VblankBelowRequired {
                vblank_us: 0,
                required_vblank_us: 1,
            })
        );

        // Exact boundary passes
        let exact_rgb = PanelBusValidator::new(46_082, 29_400, 1_515);
        assert_eq!(
            exact_rgb.validate(&RGB565_800X480_60),
            RGB565_800X480_60.compute()
        );
        let exact_spi = PanelBusValidator::new(10_000, 80_000, 0);
        assert_eq!(
            exact_spi.validate(&SPI_ST7789_240X320_80MHZ),
            SPI_ST7789_240X320_80MHZ.compute()
        );
    }

    #[test]
    fn convenience_accessors_propagate_errors() {
        let bad = DisplayTimingProfile {
            pclk_khz: 0,
            ..RGB565_800X480_60
        };
        assert_eq!(bad.refresh_mhz(), Err(DisplayTimingError::ZeroClock));
        assert_eq!(bad.hblank_us(), Err(DisplayTimingError::ZeroClock));
        assert_eq!(bad.vblank_us(), Err(DisplayTimingError::ZeroClock));
        assert_eq!(bad.frame_period_us(), Err(DisplayTimingError::ZeroClock));
        assert_eq!(bad.scanout_kb_s(), Err(DisplayTimingError::ZeroClock));
    }

    #[test]
    fn zero_profile_and_defaults() {
        assert_eq!(DisplayBusKind::default(), DisplayBusKind::MipiDsi);
        assert_eq!(DisplayTimingProfile::ZERO.bus, DisplayBusKind::MipiDsi);
        assert_eq!(DisplayTimingProfile::ZERO.width, 0);
        assert_eq!(DisplayTimingProfile::ZERO.height, 0);
        assert_eq!(DisplayTimingProfile::ZERO.pclk_khz, 0);
        assert_eq!(DisplayTimingProfile::ZERO.bpp, 0);

        let v = PanelBusValidator::new(500_000, 200_000, 0);
        assert_eq!(
            v.validate(&DisplayTimingProfile::ZERO),
            Err(DisplayTimingError::ZeroGeometry)
        );

        // SPI saturating clock multiplication avoids overflow.
        let sat = DisplayTimingProfile::spi(240, 320, u32::MAX, 16);
        assert_eq!(sat.pclk_khz, u32::MAX);
    }

    #[test]
    fn div_u64_by_u32_large_divisor_accuracy() {
        assert_eq!(div_u64_by_u16(123_456, 0), 0);
        assert_eq!(div_u64_by_u32(123_456, 0), 0);

        let dividends = [
            0u64,
            1,
            u32::MAX as u64,
            (u32::MAX as u64) + 1,
            29_400_000_000,
            64_627_000_000,
            180_633_600_000,
            0x0000_FFFF_FFFF_FFFF,
            0x1234_5678_9ABC_DEF0,
            0x8000_0000_0000_0000,
            u64::MAX - 1,
            u64::MAX,
        ];
        let divisors = [
            1u32,
            2,
            29_400,
            64_627,
            u16::MAX as u32,
            (u16::MAX as u32) + 1,
            489_984,
            1_079_120,
            1_228_800,
            0x8000_0000,
            u32::MAX - 1,
            u32::MAX,
        ];

        for &n in &dividends {
            for &d in &divisors {
                let d64 = u64::from(d);
                assert_eq!(div_u64_by_u32(n, d), n / d64, "n={n}, d={d}");
                let expected_round = n.saturating_add(d64 >> 1) / d64;
                assert_eq!(
                    div_u64_by_u32_round(n, d),
                    expected_round,
                    "round n={n}, d={d}"
                );
                let expected_ceil = n.saturating_add(d64 - 1) / d64;
                assert_eq!(
                    div_u64_by_u32_ceil(n, d),
                    expected_ceil,
                    "ceil n={n}, d={d}"
                );
            }
        }
    }

    struct StubPanel(DisplayTimingProfile);

    impl DisplayTimingInfo for StubPanel {
        fn display_timing(&self) -> DisplayTimingProfile {
            self.0
        }
    }

    fn query_generic<P: DisplayTimingInfo>(
        panel: P,
        validator: &PanelBusValidator,
    ) -> (
        DisplayTimingProfile,
        core::result::Result<DisplayTimingMetrics, DisplayTimingError>,
        core::result::Result<DisplayTimingMetrics, DisplayTimingError>,
    ) {
        (
            panel.display_timing(),
            panel.timing_metrics(),
            panel.validate_bus(validator),
        )
    }

    #[test]
    fn display_timing_info_defaults_and_blanket_refs() {
        let mut panel = StubPanel(MIPI_DSI_720X1280_60);
        let ok_host = PanelBusValidator::new(200_000, 80_000, 400);
        let tight_host = PanelBusValidator::new(150_000, 80_000, 400);

        let expected_metrics = MIPI_DSI_720X1280_60.compute();
        assert_eq!(panel.display_timing(), MIPI_DSI_720X1280_60);
        assert_eq!(panel.timing_metrics(), expected_metrics);
        assert_eq!(panel.validate_bus(&ok_host), expected_metrics);
        assert_eq!(
            panel.validate_bus(&tight_host),
            Err(DisplayTimingError::ScanoutExceedsMax {
                scanout_kb_s: 165_581,
                max_scanout_kb_s: 150_000,
            })
        );

        // Blanket impls for &T and &mut T forward display_timing, timing_metrics, and validate_bus.
        let (p_ref, m_ref, v_ref) = query_generic(&panel, &ok_host);
        assert_eq!(p_ref, MIPI_DSI_720X1280_60);
        assert_eq!(m_ref, expected_metrics);
        assert_eq!(v_ref, expected_metrics);

        let (p_mut, m_mut, v_mut) = query_generic(&mut panel, &ok_host);
        assert_eq!(p_mut, MIPI_DSI_720X1280_60);
        assert_eq!(m_mut, expected_metrics);
        assert_eq!(v_mut, expected_metrics);

        // Unsized trait objects also work through &T / &mut T.
        let dyn_ref: &dyn DisplayTimingInfo = &panel;
        assert_eq!(dyn_ref.timing_metrics(), expected_metrics);
        assert_eq!(dyn_ref.validate_bus(&ok_host), expected_metrics);

        // Unconfigured ZERO panel fails closed.
        let zero = StubPanel(DisplayTimingProfile::ZERO);
        assert_eq!(zero.display_timing(), DisplayTimingProfile::ZERO);
        assert_eq!(zero.timing_metrics(), Err(DisplayTimingError::ZeroGeometry));
        assert_eq!(
            zero.validate_bus(&ok_host),
            Err(DisplayTimingError::ZeroGeometry)
        );
    }
}
