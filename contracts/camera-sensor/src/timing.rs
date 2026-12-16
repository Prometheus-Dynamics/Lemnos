//! MIPI CSI-2 sensor clock and timing math for bare-metal targets.
//!
//! Computes pixel clock, line time, frame period, vertical blanking, and per-lane
//! MIPI bit rate from a sensor's PLL and frame geometry using integer arithmetic only.
//! Avoids 64-bit division helpers (`__udivdi3`, `__umoddi3`), variable 64-bit shifts,
//! floating-point math, `core::fmt`, and heap allocation so every calculation works
//! in `const` contexts and on 32-bit microcontrollers.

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

/// Sensor clock, PLL, frame geometry, and MIPI link parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorClockProfile {
    /// External reference clock in hertz.
    pub xclk_hz: u32,
    /// PLL feedback multiplier.
    pub pll_mult: u16,
    /// PLL pre-divider.
    pub pll_prediv: u16,
    /// PLL system/pixel clock post-divider.
    pub pll_sysdiv: u16,
    /// Horizontal total size (`HTS`) in pixel clocks.
    pub hts: u16,
    /// Vertical total size (`VTS`) in lines.
    pub vts: u16,
    /// Active image height in lines.
    pub active_height: u16,
    /// Bits per pixel (`8`, `10`, `12`, `14`, or `16`).
    pub bpp: u8,
    /// Active MIPI CSI-2 data lanes (`1`, `2`, or `4`).
    pub lanes: u8,
}

/// Timing and MIPI link metrics derived from a [`SensorClockProfile`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MipiTimingMetrics {
    /// Pixel clock in hertz, rounded to the nearest integer.
    pub pixel_clock_hz: u32,
    /// Line duration in nanoseconds, rounded to the nearest integer.
    pub line_time_ns: u32,
    /// Frame period in microseconds, rounded to the nearest integer.
    pub frame_period_us: u32,
    /// Frame rate in tenths of a frame per second, rounded to the nearest integer.
    pub fps_x10: u32,
    /// Vertical blanking length in lines (`vts - active_height`).
    pub vblank_lines: u16,
    /// Vertical blanking duration in microseconds, rounded to the nearest integer.
    pub vblank_us: u32,
    /// Per-lane MIPI data rate in megabits per second, rounded up so ceiling checks fail closed.
    pub mipi_lane_mbps: u32,
    /// Per-lane MIPI data rate in kilobits per second, rounded to the nearest integer.
    pub mipi_lane_kbps: u32,
}

/// Validation failure from [`SensorClockProfile`] or [`MipiTimingValidator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MipiTimingError {
    /// External clock frequency is zero.
    ZeroXclk,
    /// PLL multiplier, pre-divider, or system divider is zero.
    InvalidPllDivisor,
    /// Computed pixel clock is zero or exceeds `u32::MAX` Hz.
    InvalidPixelClock,
    /// `hts`, `vts`, or `active_height` is zero.
    ZeroGeometry,
    /// Bits per pixel is not one of `8`, `10`, `12`, `14`, or `16`.
    UnsupportedBpp(u8),
    /// Lane count is not one of `1`, `2`, or `4`.
    UnsupportedLanes(u8),
    /// Active height is greater than or equal to `vts`, leaving no vertical blanking.
    ActiveHeightExceedsVts { active_height: u16, vts: u16 },
    /// Sensor lane count exceeds what the receiver supports.
    TooManyLanes { requested_lanes: u8, max_lanes: u8 },
    /// Per-lane MIPI data rate exceeds the receiver's lane ceiling.
    LaneRateExceedsMax { lane_mbps: u32, max_lane_mbps: u32 },
    /// Vertical blanking duration is shorter than the receiver requires.
    VblankBelowRequired {
        vblank_us: u32,
        required_vblank_us: u32,
    },
}

impl SensorClockProfile {
    /// All-zero profile returned by unconfigured sensors.
    ///
    /// Calling [`compute`](Self::compute) or [`MipiTimingValidator::validate`] on `ZERO`
    /// fails closed with [`MipiTimingError::ZeroXclk`].
    pub const ZERO: Self = Self {
        xclk_hz: 0,
        pll_mult: 0,
        pll_prediv: 0,
        pll_sysdiv: 0,
        hts: 0,
        vts: 0,
        active_height: 0,
        bpp: 0,
        lanes: 0,
    };

    /// Computes the sensor pixel clock in hertz, rounded to the nearest integer.
    pub const fn pixel_clock_hz(&self) -> core::result::Result<u32, MipiTimingError> {
        if self.xclk_hz == 0 {
            return Err(MipiTimingError::ZeroXclk);
        }
        if self.pll_mult == 0 || self.pll_prediv == 0 || self.pll_sysdiv == 0 {
            return Err(MipiTimingError::InvalidPllDivisor);
        }
        let denom = (self.pll_prediv as u32) * (self.pll_sysdiv as u32);
        let num = (self.xclk_hz as u64) * (self.pll_mult as u64);
        let pclk = div_u64_by_u32_round(num, denom);
        if pclk == 0 || pclk > u32::MAX as u64 {
            return Err(MipiTimingError::InvalidPixelClock);
        }
        Ok(pclk as u32)
    }

    /// Computes all timing and MIPI link metrics for this sensor profile.
    pub const fn compute(&self) -> core::result::Result<MipiTimingMetrics, MipiTimingError> {
        let pclk = match self.pixel_clock_hz() {
            Ok(v) => v,
            Err(e) => return Err(e),
        };
        if self.hts == 0 || self.vts == 0 || self.active_height == 0 {
            return Err(MipiTimingError::ZeroGeometry);
        }
        if !matches!(self.bpp, 8 | 10 | 12 | 14 | 16) {
            return Err(MipiTimingError::UnsupportedBpp(self.bpp));
        }
        if !matches!(self.lanes, 1 | 2 | 4) {
            return Err(MipiTimingError::UnsupportedLanes(self.lanes));
        }
        if self.active_height >= self.vts {
            return Err(MipiTimingError::ActiveHeightExceedsVts {
                active_height: self.active_height,
                vts: self.vts,
            });
        }

        let line_time_ns = clamp_u64_to_u32(div_u64_by_u32_round(
            (self.hts as u64) * 1_000_000_000,
            pclk,
        ));
        let frame_pixels = (self.hts as u32) * (self.vts as u32);
        let frame_period_us = clamp_u64_to_u32(div_u64_by_u32_round(
            (frame_pixels as u64) * 1_000_000,
            pclk,
        ));
        let fps_x10 = clamp_u64_to_u32(div_u64_by_u32_round((pclk as u64) * 10, frame_pixels));
        let vblank_lines = self.vts - self.active_height;
        let vblank_pixels = (self.hts as u32) * (vblank_lines as u32);
        let vblank_us = clamp_u64_to_u32(div_u64_by_u32_round(
            (vblank_pixels as u64) * 1_000_000,
            pclk,
        ));
        let total_bps = (pclk as u64) * (self.bpp as u64);
        let mipi_lane_mbps = clamp_u64_to_u32(div_u64_by_u32_ceil(
            total_bps,
            (self.lanes as u32) * 1_000_000,
        ));
        let mipi_lane_kbps =
            clamp_u64_to_u32(div_u64_by_u32_round(total_bps, (self.lanes as u32) * 1_000));

        Ok(MipiTimingMetrics {
            pixel_clock_hz: pclk,
            line_time_ns,
            frame_period_us,
            fps_x10,
            vblank_lines,
            vblank_us,
            mipi_lane_mbps,
            mipi_lane_kbps,
        })
    }

    /// Computes line duration in nanoseconds.
    pub const fn line_time_ns(&self) -> core::result::Result<u32, MipiTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.line_time_ns),
            Err(e) => Err(e),
        }
    }

    /// Computes frame period in microseconds.
    pub const fn frame_period_us(&self) -> core::result::Result<u32, MipiTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.frame_period_us),
            Err(e) => Err(e),
        }
    }

    /// Computes frame rate in tenths of a frame per second.
    pub const fn fps_x10(&self) -> core::result::Result<u32, MipiTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.fps_x10),
            Err(e) => Err(e),
        }
    }

    /// Computes vertical blanking duration in microseconds.
    pub const fn vblank_us(&self) -> core::result::Result<u32, MipiTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.vblank_us),
            Err(e) => Err(e),
        }
    }

    /// Computes per-lane MIPI data rate in megabits per second (rounded up).
    pub const fn mipi_lane_mbps(&self) -> core::result::Result<u32, MipiTimingError> {
        match self.compute() {
            Ok(m) => Ok(m.mipi_lane_mbps),
            Err(e) => Err(e),
        }
    }
}

/// Checks a [`SensorClockProfile`] against a MIPI CSI-2 receiver's limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MipiTimingValidator {
    /// Maximum supported data rate per MIPI lane in megabits per second.
    pub max_lane_mbps: u32,
    /// Required vertical blanking duration in microseconds.
    pub required_vblank_us: u32,
    /// Maximum supported MIPI data lanes.
    pub max_lanes: u8,
}

impl MipiTimingValidator {
    /// Creates a validator for a receiver's lane rate ceiling, vertical blanking floor, and lane count.
    pub const fn new(max_lane_mbps: u32, required_vblank_us: u32, max_lanes: u8) -> Self {
        Self {
            max_lane_mbps,
            required_vblank_us,
            max_lanes,
        }
    }

    /// Validates `profile` against this receiver's limits and returns its computed metrics.
    pub const fn validate(
        &self,
        profile: &SensorClockProfile,
    ) -> core::result::Result<MipiTimingMetrics, MipiTimingError> {
        let metrics = match profile.compute() {
            Ok(m) => m,
            Err(e) => return Err(e),
        };
        if profile.lanes > self.max_lanes {
            return Err(MipiTimingError::TooManyLanes {
                requested_lanes: profile.lanes,
                max_lanes: self.max_lanes,
            });
        }
        if self.max_lane_mbps == 0 || metrics.mipi_lane_mbps > self.max_lane_mbps {
            return Err(MipiTimingError::LaneRateExceedsMax {
                lane_mbps: metrics.mipi_lane_mbps,
                max_lane_mbps: self.max_lane_mbps,
            });
        }
        if metrics.vblank_us < self.required_vblank_us {
            return Err(MipiTimingError::VblankBelowRequired {
                vblank_us: metrics.vblank_us,
                required_vblank_us: self.required_vblank_us,
            });
        }
        Ok(metrics)
    }
}

/// Generic `#![no_std]` timing query trait for image sensors.
///
/// Returns the live [`SensorClockProfile`] reflecting the active mode and current
/// programmed `VTS`, or [`SensorClockProfile::ZERO`] when no mode has been configured yet.
pub trait SensorTimingInfo {
    /// Returns the active [`SensorClockProfile`] at the current `VTS`.
    fn clock_profile(&self) -> SensorClockProfile;

    /// Computes derived [`MipiTimingMetrics`] for the active [`SensorClockProfile`].
    fn timing_metrics(&self) -> core::result::Result<MipiTimingMetrics, MipiTimingError> {
        self.clock_profile().compute()
    }

    /// Validates the active [`SensorClockProfile`] against `validator`.
    fn validate_timing(
        &self,
        validator: &MipiTimingValidator,
    ) -> core::result::Result<MipiTimingMetrics, MipiTimingError> {
        validator.validate(&self.clock_profile())
    }
}

impl<T: SensorTimingInfo + ?Sized> SensorTimingInfo for &T {
    fn clock_profile(&self) -> SensorClockProfile {
        (**self).clock_profile()
    }
}

impl<T: SensorTimingInfo + ?Sized> SensorTimingInfo for &mut T {
    fn clock_profile(&self) -> SensorClockProfile {
        (**self).clock_profile()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OV5647_720P_60: SensorClockProfile = SensorClockProfile {
        xclk_hz: 25_000_000,
        pll_mult: 98,
        pll_prediv: 3,
        pll_sysdiv: 10,
        hts: 1800,
        vts: 756,
        active_height: 720,
        bpp: 10,
        lanes: 2,
    };

    const OV5647_720P_50: SensorClockProfile = SensorClockProfile {
        vts: 907,
        ..OV5647_720P_60
    };

    const IMX219_720P_30: SensorClockProfile = SensorClockProfile {
        xclk_hz: 24_000_000,
        pll_mult: 76,
        pll_prediv: 2,
        pll_sysdiv: 5,
        hts: 3448,
        vts: 1763,
        active_height: 720,
        bpp: 10,
        lanes: 2,
    };

    const SC2336_1080P_30: SensorClockProfile = SensorClockProfile {
        xclk_hz: 24_000_000,
        pll_mult: 99,
        pll_prediv: 2,
        pll_sysdiv: 16,
        hts: 2200,
        vts: 1125,
        active_height: 1080,
        bpp: 10,
        lanes: 2,
    };

    #[test]
    fn ov5647_720p_60_datasheet_timings() {
        const METRICS: MipiTimingMetrics = match OV5647_720P_60.compute() {
            Ok(m) => m,
            Err(_) => panic!("OV5647 720p@60 must compute in const"),
        };
        assert_eq!(METRICS.pixel_clock_hz, 81_666_667);
        assert_eq!(METRICS.line_time_ns, 22_041);
        assert_eq!(METRICS.frame_period_us, 16_663);
        assert_eq!(METRICS.fps_x10, 600);
        assert_eq!(METRICS.vblank_lines, 36);
        assert_eq!(METRICS.vblank_us, 793);
        assert_eq!(METRICS.mipi_lane_mbps, 409);
        assert_eq!(METRICS.mipi_lane_kbps, 408_333);

        assert_eq!(OV5647_720P_60.line_time_ns(), Ok(22_041));
        assert_eq!(OV5647_720P_60.frame_period_us(), Ok(16_663));
        assert_eq!(OV5647_720P_60.fps_x10(), Ok(600));
        assert_eq!(OV5647_720P_60.vblank_us(), Ok(793));
        assert_eq!(OV5647_720P_60.mipi_lane_mbps(), Ok(409));
    }

    #[test]
    fn ov5647_720p_50_datasheet_timings() {
        let m = OV5647_720P_50.compute().unwrap();
        assert_eq!(m.pixel_clock_hz, 81_666_667);
        assert_eq!(m.line_time_ns, 22_041);
        assert_eq!(m.frame_period_us, 19_991);
        assert_eq!(m.fps_x10, 500);
        assert_eq!(m.vblank_lines, 187);
        assert_eq!(m.vblank_us, 4_122);
        assert_eq!(m.mipi_lane_mbps, 409);
        assert_eq!(m.mipi_lane_kbps, 408_333);
    }

    #[test]
    fn imx219_720p_30_datasheet_timings() {
        let m = IMX219_720P_30.compute().unwrap();
        assert_eq!(m.pixel_clock_hz, 182_400_000);
        assert_eq!(m.line_time_ns, 18_904);
        assert_eq!(m.frame_period_us, 33_327);
        assert_eq!(m.fps_x10, 300);
        assert_eq!(m.vblank_lines, 1043);
        assert_eq!(m.vblank_us, 19_716);
        assert_eq!(m.mipi_lane_mbps, 912);
        assert_eq!(m.mipi_lane_kbps, 912_000);
    }

    #[test]
    fn sc2336_1080p_30_datasheet_timings() {
        let m = SC2336_1080P_30.compute().unwrap();
        assert_eq!(m.pixel_clock_hz, 74_250_000);
        assert_eq!(m.line_time_ns, 29_630);
        assert_eq!(m.frame_period_us, 33_333);
        assert_eq!(m.fps_x10, 300);
        assert_eq!(m.vblank_lines, 45);
        assert_eq!(m.vblank_us, 1_333);
        assert_eq!(m.mipi_lane_mbps, 372);
        assert_eq!(m.mipi_lane_kbps, 371_250);
    }

    #[test]
    fn rejects_every_error_variant() {
        // ZeroXclk
        let p = SensorClockProfile {
            xclk_hz: 0,
            ..OV5647_720P_60
        };
        assert_eq!(p.pixel_clock_hz(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(p.compute(), Err(MipiTimingError::ZeroXclk));

        // InvalidPllDivisor (mult, prediv, sysdiv)
        assert_eq!(
            SensorClockProfile {
                pll_mult: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::InvalidPllDivisor)
        );
        assert_eq!(
            SensorClockProfile {
                pll_prediv: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::InvalidPllDivisor)
        );
        assert_eq!(
            SensorClockProfile {
                pll_sysdiv: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::InvalidPllDivisor)
        );

        // InvalidPixelClock (underflow to 0 and overflow past u32::MAX)
        assert_eq!(
            SensorClockProfile {
                xclk_hz: 1,
                pll_mult: 1,
                pll_prediv: 100,
                pll_sysdiv: 100,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::InvalidPixelClock)
        );
        assert_eq!(
            SensorClockProfile {
                xclk_hz: u32::MAX,
                pll_mult: 2,
                pll_prediv: 1,
                pll_sysdiv: 1,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::InvalidPixelClock)
        );

        // ZeroGeometry (hts, vts, active_height)
        assert_eq!(
            SensorClockProfile {
                hts: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::ZeroGeometry)
        );
        assert_eq!(
            SensorClockProfile {
                vts: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::ZeroGeometry)
        );
        assert_eq!(
            SensorClockProfile {
                active_height: 0,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::ZeroGeometry)
        );

        // UnsupportedBpp
        for bad_bpp in [0, 6, 9, 11, 24] {
            assert_eq!(
                SensorClockProfile {
                    bpp: bad_bpp,
                    ..OV5647_720P_60
                }
                .compute(),
                Err(MipiTimingError::UnsupportedBpp(bad_bpp))
            );
        }
        for good_bpp in [8, 10, 12, 14, 16] {
            assert!(
                SensorClockProfile {
                    bpp: good_bpp,
                    ..OV5647_720P_60
                }
                .compute()
                .is_ok()
            );
        }

        // UnsupportedLanes
        for bad_lanes in [0, 3, 5, 8] {
            assert_eq!(
                SensorClockProfile {
                    lanes: bad_lanes,
                    ..OV5647_720P_60
                }
                .compute(),
                Err(MipiTimingError::UnsupportedLanes(bad_lanes))
            );
        }
        for good_lanes in [1, 2, 4] {
            assert!(
                SensorClockProfile {
                    lanes: good_lanes,
                    ..OV5647_720P_60
                }
                .compute()
                .is_ok()
            );
        }

        // ActiveHeightExceedsVts (equal and strictly greater)
        assert_eq!(
            SensorClockProfile {
                vts: 720,
                active_height: 720,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::ActiveHeightExceedsVts {
                active_height: 720,
                vts: 720,
            })
        );
        assert_eq!(
            SensorClockProfile {
                vts: 700,
                active_height: 720,
                ..OV5647_720P_60
            }
            .compute(),
            Err(MipiTimingError::ActiveHeightExceedsVts {
                active_height: 720,
                vts: 700,
            })
        );

        // TooManyLanes
        let one_lane_rx = MipiTimingValidator::new(1500, 500, 1);
        assert_eq!(
            one_lane_rx.validate(&OV5647_720P_60),
            Err(MipiTimingError::TooManyLanes {
                requested_lanes: 2,
                max_lanes: 1,
            })
        );

        // LaneRateExceedsMax (normal ceiling and zero ceiling)
        let slow_rx = MipiTimingValidator::new(408, 500, 2);
        assert_eq!(
            slow_rx.validate(&OV5647_720P_60),
            Err(MipiTimingError::LaneRateExceedsMax {
                lane_mbps: 409,
                max_lane_mbps: 408,
            })
        );
        let zero_rate_rx = MipiTimingValidator::new(0, 0, 4);
        assert_eq!(
            zero_rate_rx.validate(&OV5647_720P_60),
            Err(MipiTimingError::LaneRateExceedsMax {
                lane_mbps: 409,
                max_lane_mbps: 0,
            })
        );

        // VblankBelowRequired
        let strict_vblank_rx = MipiTimingValidator::new(1500, 1_000, 2);
        assert_eq!(
            strict_vblank_rx.validate(&OV5647_720P_60),
            Err(MipiTimingError::VblankBelowRequired {
                vblank_us: 793,
                required_vblank_us: 1_000,
            })
        );

        // Valid pass at exact boundary
        let exact_rx = MipiTimingValidator::new(409, 793, 2);
        assert_eq!(exact_rx.validate(&OV5647_720P_60), OV5647_720P_60.compute());
    }

    #[test]
    fn convenience_accessors_propagate_errors() {
        let bad = SensorClockProfile {
            xclk_hz: 0,
            ..OV5647_720P_60
        };
        assert_eq!(bad.line_time_ns(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(bad.frame_period_us(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(bad.fps_x10(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(bad.vblank_us(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(bad.mipi_lane_mbps(), Err(MipiTimingError::ZeroXclk));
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
            1_800_000_000_000,
            3_596_264_000_000,
            0x0000_FFFF_FFFF_FFFF,
            0x1234_5678_9ABC_DEF0,
            0x8000_0000_0000_0000,
            u64::MAX - 1,
            u64::MAX,
        ];
        let divisors = [
            1u32,
            2,
            30,
            1_000,
            u16::MAX as u32,
            (u16::MAX as u32) + 1,
            74_250_000,
            81_666_667,
            182_400_000,
            1_000_000_000,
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

    struct DummySensor {
        profile: Option<SensorClockProfile>,
    }

    impl SensorTimingInfo for DummySensor {
        fn clock_profile(&self) -> SensorClockProfile {
            self.profile.unwrap_or(SensorClockProfile::ZERO)
        }
    }

    #[test]
    fn zero_profile_fails_closed_with_zero_xclk() {
        const ZERO: SensorClockProfile = SensorClockProfile::ZERO;
        assert_eq!(ZERO.xclk_hz, 0);
        assert_eq!(ZERO.pll_mult, 0);
        assert_eq!(ZERO.pll_prediv, 0);
        assert_eq!(ZERO.pll_sysdiv, 0);
        assert_eq!(ZERO.hts, 0);
        assert_eq!(ZERO.vts, 0);
        assert_eq!(ZERO.active_height, 0);
        assert_eq!(ZERO.bpp, 0);
        assert_eq!(ZERO.lanes, 0);
        assert_eq!(ZERO.pixel_clock_hz(), Err(MipiTimingError::ZeroXclk));
        assert_eq!(ZERO.compute(), Err(MipiTimingError::ZeroXclk));
        let rx = MipiTimingValidator::new(1_500, 100, 4);
        assert_eq!(rx.validate(&ZERO), Err(MipiTimingError::ZeroXclk));
    }

    #[test]
    fn sensor_timing_info_forwards_through_refs_and_tracks_vts() {
        fn query<S: SensorTimingInfo>(
            sensor: S,
            rx: &MipiTimingValidator,
        ) -> (
            SensorClockProfile,
            Result<MipiTimingMetrics, MipiTimingError>,
            Result<MipiTimingMetrics, MipiTimingError>,
        ) {
            (
                sensor.clock_profile(),
                sensor.timing_metrics(),
                sensor.validate_timing(rx),
            )
        }

        let rx = MipiTimingValidator::new(500, 1_000, 2);
        let mut sensor = DummySensor { profile: None };

        // Unconfigured sensor fails closed via &T, &mut T, and trait object.
        let (p0, m0, v0) = query(&sensor, &rx);
        assert_eq!(p0, SensorClockProfile::ZERO);
        assert_eq!(m0, Err(MipiTimingError::ZeroXclk));
        assert_eq!(v0, Err(MipiTimingError::ZeroXclk));

        let (p1, m1, v1) = query(&mut sensor, &rx);
        assert_eq!(p1, SensorClockProfile::ZERO);
        assert_eq!(m1, Err(MipiTimingError::ZeroXclk));
        assert_eq!(v1, Err(MipiTimingError::ZeroXclk));

        let dyn_ref: &dyn SensorTimingInfo = &sensor;
        assert_eq!(query(dyn_ref, &rx).1, Err(MipiTimingError::ZeroXclk));

        // Configured at 60 fps (vblank = 793 us < 1000 us required -> validator rejects).
        sensor.profile = Some(OV5647_720P_60);
        let (p60, m60, v60) = query(&sensor, &rx);
        assert_eq!(p60, OV5647_720P_60);
        assert_eq!(m60, OV5647_720P_60.compute());
        assert_eq!(
            v60,
            Err(MipiTimingError::VblankBelowRequired {
                vblank_us: 793,
                required_vblank_us: 1_000,
            })
        );

        // Increase VTS to 50 fps (vblank = 4122 us >= 1000 us -> validator accepts).
        sensor.profile = Some(OV5647_720P_50);
        let (p50, m50, v50) = query(&mut sensor, &rx);
        assert_eq!(p50, OV5647_720P_50);
        assert_eq!(m50, OV5647_720P_50.compute());
        assert_eq!(v50, OV5647_720P_50.compute());
    }
}
