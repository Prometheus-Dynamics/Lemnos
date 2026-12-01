//! Frame and blanking flush budget math for display dirty-rectangle band plans.
//!
//! Pairs a validated [`DisplayTimingProfile`] with a transfer throughput ceiling to estimate
//! per-band and total flush duration over a [`DirtyBandIter`] without heap allocation,
//! floating-point math, `core::fmt`, 64-bit division helpers (`__udivdi3`, `__umoddi3`), or
//! variable 64-bit shifts.

use crate::Window;
use crate::bands::{BandPlanError, DirtyBandIter, DirtyRectBandPlanner};
use crate::timing::{DisplayTimingError, DisplayTimingMetrics, DisplayTimingProfile};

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

/// Classification of a band flush plan against vertical blanking and frame budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FlushVerdict {
    /// Total transfer fits inside vertical blanking (`total_transfer_us <= vblank_us`).
    ///
    /// Also returned for an empty zero-band flush.
    FitsInVblank = 0,
    /// Total transfer exceeds vertical blanking but completes within one frame period.
    FitsInFrame = 1,
    /// Total transfer exceeds one frame period and slips VSYNC.
    ExceedsFrameBudget = 2,
}

/// Error returned while constructing or evaluating a [`DisplayFlushBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlushBudgetError {
    /// Panel timing profile failed validation.
    InvalidTiming(DisplayTimingError),
    /// Dirty-rectangle band plan failed validation.
    InvalidBandPlan(BandPlanError),
    /// Configured bus or pixel-accelerator throughput is zero.
    ZeroThroughput,
    /// Converting configured throughput into kilobits per second overflowed `u32`.
    ThroughputOverflow,
}

/// Transfer time and headroom summary for one dirty-rectangle band plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BandFlushPlanSummary {
    /// Number of bands emitted by the plan.
    pub slice_count: u32,
    /// Total pixel bytes across all bands (saturating at `u32::MAX`).
    pub total_bytes: u32,
    /// Largest single band payload in bytes.
    pub max_slice_bytes: u32,
    /// Longest single band transfer duration in microseconds, including per-band overhead.
    pub worst_slice_us: u32,
    /// Sum of transfer durations across all bands in microseconds (saturating at `u32::MAX`).
    pub total_transfer_us: u32,
    /// Panel full-frame period in microseconds.
    pub frame_period_us: u32,
    /// Panel vertical blanking duration in microseconds.
    pub vblank_us: u32,
    /// Remaining vertical blanking margin (`vblank_us.saturating_sub(total_transfer_us)`).
    pub vblank_headroom_us: u32,
    /// Remaining frame-period margin (`frame_period_us.saturating_sub(total_transfer_us)`).
    pub frame_headroom_us: u32,
    /// Verdict against vertical blanking and frame-period budgets.
    pub verdict: FlushVerdict,
}

/// Evaluates whether a dirty-rectangle band plan fits inside a display's blanking or frame budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DisplayFlushBudget {
    timing: DisplayTimingMetrics,
    bus_kbps: u32,
    band_overhead_us: u32,
}

impl DisplayFlushBudget {
    /// Builds a flush budget from a panel timing profile and transfer throughput in kilobits/sec.
    ///
    /// Rejects zero throughput with [`FlushBudgetError::ZeroThroughput`] and invalid timing
    /// profiles with [`FlushBudgetError::InvalidTiming`].
    pub const fn from_bus_kbps(
        profile: &DisplayTimingProfile,
        bus_kbps: u32,
    ) -> core::result::Result<Self, FlushBudgetError> {
        if bus_kbps == 0 {
            return Err(FlushBudgetError::ZeroThroughput);
        }
        let timing = match profile.compute() {
            Ok(metrics) => metrics,
            Err(err) => return Err(FlushBudgetError::InvalidTiming(err)),
        };
        Ok(Self {
            timing,
            bus_kbps,
            band_overhead_us: 0,
        })
    }

    /// Builds a flush budget from a panel timing profile and pixel-accelerator throughput in Mbps.
    ///
    /// Multiplies `ppa_mbps` by `1_000` to obtain kilobits per second, failing with
    /// [`FlushBudgetError::ThroughputOverflow`] if the product exceeds `u32::MAX`.
    pub const fn from_ppa_mbps(
        profile: &DisplayTimingProfile,
        ppa_mbps: u32,
    ) -> core::result::Result<Self, FlushBudgetError> {
        let Some(bus_kbps) = ppa_mbps.checked_mul(1_000) else {
            return Err(FlushBudgetError::ThroughputOverflow);
        };
        Self::from_bus_kbps(profile, bus_kbps)
    }

    /// Builds a flush budget from a panel timing profile and throughput in kB/s (1000 B/s).
    ///
    /// Multiplies `throughput_kb_s` by `8` to obtain kilobits per second, failing with
    /// [`FlushBudgetError::ThroughputOverflow`] if the product exceeds `u32::MAX`.
    pub const fn from_throughput_kb_s(
        profile: &DisplayTimingProfile,
        throughput_kb_s: u32,
    ) -> core::result::Result<Self, FlushBudgetError> {
        let Some(bus_kbps) = throughput_kb_s.checked_mul(8) else {
            return Err(FlushBudgetError::ThroughputOverflow);
        };
        Self::from_bus_kbps(profile, bus_kbps)
    }

    /// Sets fixed per-band setup overhead in microseconds (for example window commands or DMA setup).
    pub const fn with_band_overhead_us(mut self, band_overhead_us: u32) -> Self {
        self.band_overhead_us = band_overhead_us;
        self
    }

    /// Returns the validated display timing metrics held by this budget.
    pub const fn timing_metrics(&self) -> DisplayTimingMetrics {
        self.timing
    }

    /// Returns the configured transfer throughput in kilobits per second.
    pub const fn bus_kbps(&self) -> u32 {
        self.bus_kbps
    }

    /// Returns the fixed per-band overhead in microseconds.
    pub const fn band_overhead_us(&self) -> u32 {
        self.band_overhead_us
    }

    /// Computes transfer duration in microseconds for one band of `byte_len` bytes, rounded up.
    ///
    /// Returns `0` when `byte_len == 0`. Adds `band_overhead_us` using saturating arithmetic.
    pub const fn band_transfer_us(&self, byte_len: u32) -> u32 {
        if byte_len == 0 {
            return 0;
        }
        let data_us = clamp_u64_to_u32(div_u64_by_u32_ceil(
            (byte_len as u64).saturating_mul(8_000),
            self.bus_kbps,
        ));
        data_us.saturating_add(self.band_overhead_us)
    }

    /// Evaluates every band yielded by `iter` without heap allocation.
    pub fn evaluate_iter(&self, iter: DirtyBandIter) -> BandFlushPlanSummary {
        let mut slice_count = 0u32;
        let mut total_bytes = 0u32;
        let mut max_slice_bytes = 0u32;
        let mut worst_slice_us = 0u32;
        let mut total_transfer_us = 0u32;

        for band in iter {
            let slice_us = self.band_transfer_us(band.byte_len);
            slice_count = slice_count.saturating_add(1);
            total_bytes = total_bytes.saturating_add(band.byte_len);
            if band.byte_len > max_slice_bytes {
                max_slice_bytes = band.byte_len;
            }
            if slice_us > worst_slice_us {
                worst_slice_us = slice_us;
            }
            total_transfer_us = total_transfer_us.saturating_add(slice_us);
        }

        let verdict = if total_transfer_us <= self.timing.vblank_us {
            FlushVerdict::FitsInVblank
        } else if total_transfer_us <= self.timing.frame_period_us {
            FlushVerdict::FitsInFrame
        } else {
            FlushVerdict::ExceedsFrameBudget
        };

        BandFlushPlanSummary {
            slice_count,
            total_bytes,
            max_slice_bytes,
            worst_slice_us,
            total_transfer_us,
            frame_period_us: self.timing.frame_period_us,
            vblank_us: self.timing.vblank_us,
            vblank_headroom_us: self.timing.vblank_us.saturating_sub(total_transfer_us),
            frame_headroom_us: self
                .timing
                .frame_period_us
                .saturating_sub(total_transfer_us),
            verdict,
        }
    }

    /// Plans the dirty rectangle `(x, y, width, height)` with `planner` and evaluates its budget.
    pub fn evaluate_rect(
        &self,
        planner: &DirtyRectBandPlanner,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> core::result::Result<BandFlushPlanSummary, FlushBudgetError> {
        let iter = planner
            .plan_rect(x, y, width, height)
            .map_err(FlushBudgetError::InvalidBandPlan)?;
        Ok(self.evaluate_iter(iter))
    }

    /// Plans `window` with `planner` and evaluates its flush budget.
    pub fn evaluate_window(
        &self,
        planner: &DirtyRectBandPlanner,
        window: Window,
    ) -> core::result::Result<BandFlushPlanSummary, FlushBudgetError> {
        let iter = planner
            .plan_window(window)
            .map_err(FlushBudgetError::InvalidBandPlan)?;
        Ok(self.evaluate_iter(iter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::DisplayBusKind;

    /// 800x1280 MIPI-DSI RGB565 panel at 68.700 Hz (`vblank_us = 398`, `frame_period_us = 14_556`).
    const DSI_800X1280_68_7HZ: DisplayTimingProfile = DisplayTimingProfile::video(
        DisplayBusKind::MipiDsi,
        800,
        1280,
        20,
        20,
        20,
        12,
        20,
        4,
        77_752,
        16,
    );

    /// 800x480 RGB565 parallel panel at 25.001 Hz (`vblank_us = 3_636`, `frame_period_us = 39_999`).
    const RGB_800X480_25HZ: DisplayTimingProfile = DisplayTimingProfile::video(
        DisplayBusKind::RgbParallel,
        800,
        480,
        40,
        40,
        48,
        32,
        13,
        3,
        12_250,
        16,
    );

    const SPI_240X320_80MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 80, 16);
    const SPI_240X320_40MHZ: DisplayTimingProfile = DisplayTimingProfile::spi(240, 320, 40, 16);

    #[test]
    fn dsi_68_7hz_ppa_widget_full_and_throttled_verdicts() {
        let budget_kb = DisplayFlushBudget::from_throughput_kb_s(&DSI_800X1280_68_7HZ, 200_000)
            .expect("valid DSI 200 MB/s budget");
        let budget_mbps = DisplayFlushBudget::from_ppa_mbps(&DSI_800X1280_68_7HZ, 1_600)
            .expect("valid DSI 1600 Mbps budget");
        assert_eq!(budget_kb, budget_mbps);
        assert_eq!(budget_kb.bus_kbps(), 1_600_000);
        assert_eq!(budget_kb.band_overhead_us(), 0);

        let metrics = budget_kb.timing_metrics();
        assert_eq!(metrics.refresh_mhz, 68_700);
        assert_eq!(metrics.vblank_us, 398);
        assert_eq!(metrics.frame_period_us, 14_556);

        let planner =
            DirtyRectBandPlanner::new(800, 1280, 16, 61_440, 16).expect("valid PPA planner");

        // Small widget dirty rect fits completely inside vertical blanking.
        let widget = budget_kb
            .evaluate_rect(&planner, 13, 25, 190, 95)
            .expect("widget plan");
        assert_eq!(
            widget,
            BandFlushPlanSummary {
                slice_count: 1,
                total_bytes: 46_592,
                max_slice_bytes: 46_592,
                worst_slice_us: 233,
                total_transfer_us: 233,
                frame_period_us: 14_556,
                vblank_us: 398,
                vblank_headroom_us: 165,
                frame_headroom_us: 14_323,
                verdict: FlushVerdict::FitsInVblank,
            }
        );

        // Full-screen dirty rect fits inside one frame period without VSYNC slip.
        let full = budget_kb
            .evaluate_window(&planner, Window::full(800, 1280))
            .expect("full plan");
        assert_eq!(
            full,
            BandFlushPlanSummary {
                slice_count: 40,
                total_bytes: 2_048_000,
                max_slice_bytes: 51_200,
                worst_slice_us: 256,
                total_transfer_us: 10_240,
                frame_period_us: 14_556,
                vblank_us: 398,
                vblank_headroom_us: 0,
                frame_headroom_us: 4_316,
                verdict: FlushVerdict::FitsInFrame,
            }
        );

        // Throttled 100 MB/s bus cannot finish a full frame before VSYNC.
        let throttled = DisplayFlushBudget::from_throughput_kb_s(&DSI_800X1280_68_7HZ, 100_000)
            .expect("valid throttled budget");
        let slip = throttled
            .evaluate_rect(&planner, 0, 0, 800, 1280)
            .expect("throttled full plan");
        assert_eq!(
            slip,
            BandFlushPlanSummary {
                slice_count: 40,
                total_bytes: 2_048_000,
                max_slice_bytes: 51_200,
                worst_slice_us: 512,
                total_transfer_us: 20_480,
                frame_period_us: 14_556,
                vblank_us: 398,
                vblank_headroom_us: 0,
                frame_headroom_us: 0,
                verdict: FlushVerdict::ExceedsFrameBudget,
            }
        );
    }

    #[test]
    fn rgb_parallel_25hz_widget_full_and_slow_bus_verdicts() {
        let budget = DisplayFlushBudget::from_throughput_kb_s(&RGB_800X480_25HZ, 50_000)
            .expect("valid RGB 50 MB/s budget");
        let metrics = budget.timing_metrics();
        assert_eq!(metrics.refresh_mhz, 25_001);
        assert_eq!(metrics.vblank_us, 3_636);
        assert_eq!(metrics.frame_period_us, 39_999);

        let planner =
            DirtyRectBandPlanner::new(800, 480, 16, 61_440, 16).expect("valid RGB planner");

        // Partial widget update fits comfortably inside the 3.6 ms vblank window.
        let widget = budget
            .evaluate_rect(&planner, 16, 32, 320, 160)
            .expect("widget plan");
        assert_eq!(
            widget,
            BandFlushPlanSummary {
                slice_count: 2,
                total_bytes: 102_400,
                max_slice_bytes: 61_440,
                worst_slice_us: 1_229,
                total_transfer_us: 2_049,
                frame_period_us: 39_999,
                vblank_us: 3_636,
                vblank_headroom_us: 1_587,
                frame_headroom_us: 37_950,
                verdict: FlushVerdict::FitsInVblank,
            }
        );

        // Full-frame update exceeds vblank but finishes well inside the 40 ms frame.
        let full = budget
            .evaluate_window(&planner, Window::full(800, 480))
            .expect("full RGB plan");
        assert_eq!(
            full,
            BandFlushPlanSummary {
                slice_count: 15,
                total_bytes: 768_000,
                max_slice_bytes: 51_200,
                worst_slice_us: 1_024,
                total_transfer_us: 15_360,
                frame_period_us: 39_999,
                vblank_us: 3_636,
                vblank_headroom_us: 0,
                frame_headroom_us: 24_639,
                verdict: FlushVerdict::FitsInFrame,
            }
        );

        // Slow 16 MB/s transfer exceeds the 25 Hz frame period.
        let slow = DisplayFlushBudget::from_throughput_kb_s(&RGB_800X480_25HZ, 16_000)
            .expect("valid slow RGB budget");
        let exceeded = slow
            .evaluate_rect(&planner, 0, 0, 800, 480)
            .expect("slow RGB plan");
        assert_eq!(
            exceeded,
            BandFlushPlanSummary {
                slice_count: 15,
                total_bytes: 768_000,
                max_slice_bytes: 51_200,
                worst_slice_us: 3_200,
                total_transfer_us: 48_000,
                frame_period_us: 39_999,
                vblank_us: 3_636,
                vblank_headroom_us: 0,
                frame_headroom_us: 0,
                verdict: FlushVerdict::ExceedsFrameBudget,
            }
        );
    }

    #[test]
    fn spi_st7789_80mhz_and_40mhz_strips_and_band_overhead() {
        let planner = DirtyRectBandPlanner::new(240, 320, 1, 4_096, 16).expect("valid SPI planner");

        // 80 MHz SPI: 40 strips of 3_840 B = 15_360 us exact, equal to frame_period_us.
        let spi80 = DisplayFlushBudget::from_bus_kbps(&SPI_240X320_80MHZ, 80_000)
            .expect("valid 80 MHz SPI budget");
        let summary80 = spi80
            .evaluate_rect(&planner, 0, 0, 240, 320)
            .expect("80 MHz SPI full plan");
        assert_eq!(
            summary80,
            BandFlushPlanSummary {
                slice_count: 40,
                total_bytes: 153_600,
                max_slice_bytes: 3_840,
                worst_slice_us: 384,
                total_transfer_us: 15_360,
                frame_period_us: 15_360,
                vblank_us: 0,
                vblank_headroom_us: 0,
                frame_headroom_us: 0,
                verdict: FlushVerdict::FitsInFrame,
            }
        );

        // Adding 10 us per-band command overhead pushes 80 MHz SPI over its frame budget.
        let spi80_overhead = spi80.with_band_overhead_us(10);
        assert_eq!(spi80_overhead.band_overhead_us(), 10);
        assert_eq!(spi80_overhead.band_transfer_us(0), 0);
        assert_eq!(spi80_overhead.band_transfer_us(3_840), 394);
        let summary80_oh = spi80_overhead
            .evaluate_rect(&planner, 0, 0, 240, 320)
            .expect("80 MHz SPI overhead plan");
        assert_eq!(
            summary80_oh,
            BandFlushPlanSummary {
                slice_count: 40,
                total_bytes: 153_600,
                max_slice_bytes: 3_840,
                worst_slice_us: 394,
                total_transfer_us: 15_760,
                frame_period_us: 15_360,
                vblank_us: 0,
                vblank_headroom_us: 0,
                frame_headroom_us: 0,
                verdict: FlushVerdict::ExceedsFrameBudget,
            }
        );

        // 40 MHz SPI: 40 strips of 3_840 B = 30_720 us exact, equal to its 40 MHz frame period.
        let spi40 = DisplayFlushBudget::from_bus_kbps(&SPI_240X320_40MHZ, 40_000)
            .expect("valid 40 MHz SPI budget");
        let summary40 = spi40
            .evaluate_window(&planner, Window::full(240, 320))
            .expect("40 MHz SPI full plan");
        assert_eq!(
            summary40,
            BandFlushPlanSummary {
                slice_count: 40,
                total_bytes: 153_600,
                max_slice_bytes: 3_840,
                worst_slice_us: 768,
                total_transfer_us: 30_720,
                frame_period_us: 30_720,
                vblank_us: 0,
                vblank_headroom_us: 0,
                frame_headroom_us: 0,
                verdict: FlushVerdict::FitsInFrame,
            }
        );
    }

    #[test]
    fn empty_dirty_rect_is_zero_transfer_and_fits_in_vblank() {
        let dsi = DisplayFlushBudget::from_ppa_mbps(&DSI_800X1280_68_7HZ, 1_600)
            .expect("valid DSI budget")
            .with_band_overhead_us(50);
        let dsi_planner = DirtyRectBandPlanner::new(800, 1280, 16, 61_440, 16).expect("planner");

        let empty_dsi = dsi
            .evaluate_rect(&dsi_planner, 100, 100, 0, 64)
            .expect("empty rect");
        assert_eq!(
            empty_dsi,
            BandFlushPlanSummary {
                slice_count: 0,
                total_bytes: 0,
                max_slice_bytes: 0,
                worst_slice_us: 0,
                total_transfer_us: 0,
                frame_period_us: 14_556,
                vblank_us: 398,
                vblank_headroom_us: 398,
                frame_headroom_us: 14_556,
                verdict: FlushVerdict::FitsInVblank,
            }
        );

        // Even with vblank_us == 0 (SPI), an empty 0-band flush returns FitsInVblank.
        let spi = DisplayFlushBudget::from_bus_kbps(&SPI_240X320_80MHZ, 80_000).expect("valid SPI");
        let spi_planner = DirtyRectBandPlanner::new(240, 320, 1, 4_096, 16).expect("planner");
        let empty_spi = spi
            .evaluate_rect(&spi_planner, 240, 0, 16, 16)
            .expect("out-of-bounds rect");
        assert_eq!(
            empty_spi,
            BandFlushPlanSummary {
                slice_count: 0,
                total_bytes: 0,
                max_slice_bytes: 0,
                worst_slice_us: 0,
                total_transfer_us: 0,
                frame_period_us: 15_360,
                vblank_us: 0,
                vblank_headroom_us: 0,
                frame_headroom_us: 15_360,
                verdict: FlushVerdict::FitsInVblank,
            }
        );
    }

    #[test]
    fn error_variants_cover_timing_band_plan_zero_and_overflow() {
        assert_eq!(
            DisplayFlushBudget::from_bus_kbps(&DisplayTimingProfile::ZERO, 80_000),
            Err(FlushBudgetError::InvalidTiming(
                DisplayTimingError::ZeroGeometry
            ))
        );

        let mut zero_clock = DSI_800X1280_68_7HZ;
        zero_clock.pclk_khz = 0;
        assert_eq!(
            DisplayFlushBudget::from_bus_kbps(&zero_clock, 80_000),
            Err(FlushBudgetError::InvalidTiming(
                DisplayTimingError::ZeroClock
            ))
        );

        assert_eq!(
            DisplayFlushBudget::from_bus_kbps(&DSI_800X1280_68_7HZ, 0),
            Err(FlushBudgetError::ZeroThroughput)
        );
        assert_eq!(
            DisplayFlushBudget::from_ppa_mbps(&DSI_800X1280_68_7HZ, 0),
            Err(FlushBudgetError::ZeroThroughput)
        );
        assert_eq!(
            DisplayFlushBudget::from_throughput_kb_s(&DSI_800X1280_68_7HZ, 0),
            Err(FlushBudgetError::ZeroThroughput)
        );

        assert_eq!(
            DisplayFlushBudget::from_ppa_mbps(&DSI_800X1280_68_7HZ, u32::MAX / 1_000 + 1),
            Err(FlushBudgetError::ThroughputOverflow)
        );
        assert_eq!(
            DisplayFlushBudget::from_throughput_kb_s(&DSI_800X1280_68_7HZ, u32::MAX / 8 + 1),
            Err(FlushBudgetError::ThroughputOverflow)
        );

        let budget = DisplayFlushBudget::from_bus_kbps(&DSI_800X1280_68_7HZ, 1_600_000)
            .expect("valid budget");
        let tiny_planner = DirtyRectBandPlanner::new(800, 1280, 16, 256, 16).expect("tiny planner");
        assert_eq!(
            budget.evaluate_rect(&tiny_planner, 0, 0, 800, 1280),
            Err(FlushBudgetError::InvalidBandPlan(
                BandPlanError::SliceTooSmall {
                    required_bytes: 512,
                    max_bytes_per_slice: 256,
                }
            ))
        );
        assert_eq!(
            budget.evaluate_window(&tiny_planner, Window::full(800, 1280)),
            Err(FlushBudgetError::InvalidBandPlan(
                BandPlanError::SliceTooSmall {
                    required_bytes: 512,
                    max_bytes_per_slice: 256,
                }
            ))
        );
    }

    #[test]
    fn const_construction_and_band_transfer_saturation() {
        const BUDGET: DisplayFlushBudget =
            match DisplayFlushBudget::from_bus_kbps(&SPI_240X320_80MHZ, 1) {
                Ok(b) => b.with_band_overhead_us(100),
                Err(_) => panic!("valid const budget"),
            };
        const MAX_US: u32 = BUDGET.band_transfer_us(u32::MAX);
        const ZERO_US: u32 = BUDGET.band_transfer_us(0);

        assert_eq!(BUDGET.bus_kbps(), 1);
        assert_eq!(BUDGET.band_overhead_us(), 100);
        assert_eq!(MAX_US, u32::MAX);
        assert_eq!(ZERO_US, 0);

        // Exact ceiling division on non-multiple byte counts.
        let exact = DisplayFlushBudget::from_bus_kbps(&SPI_240X320_80MHZ, 80_000).expect("spi80");
        assert_eq!(exact.band_transfer_us(1), 1);
        assert_eq!(exact.band_transfer_us(10), 1);
        assert_eq!(exact.band_transfer_us(11), 2);
    }
}
