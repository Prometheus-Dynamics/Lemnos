//! Generic, board-agnostic OmniVision OV2735 2 MP (`1920x1080`) ultra-low-power 2-lane MIPI-CSI
//! CMOS image sensor driver over paged 8-bit I2C (`0x3C` default / `0x3D` alternate address,
//! page select register `0xFD`).
//!
//! Status: `untested on board`.
//!
//! Supports `Fhd1920x1080Fps30` and `Hd1280x720Fps60` 10-bit RAW (`Raw10`) modes, paged chip ID
//! verification (`Page 0`: `0x02 == 0x27`, `0x03 == 0x35`), cached `0xFD` page switching,
//! pure-32-bit `84 MHz` `VTS` frame-rate & manual exposure (`Page 1`: `0x03..=0x04`) control,
//! linear `1/16x` analog gain (`Page 1`: `0x24`, `0x10..=0xF8`), atomic frame-sync commit
//! (`Page 1`: `0x01`), HFLIP/VFLIP (`Page 1`: `0x39`), colorbar test pattern (`Page 1`: `0xB2`),
//! and caller-supplied paged board register tables via [`Ov2735::init_with_table`]. Operates
//! purely in `#![no_std]` with zero floating-point codegen, zero `__udivdi3`, and zero
//! steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register map (`0xFD` page selector; Page 0 `0x02..=0x03`, `0x20`; Page 1 `0x01`, `0x03..=0x06`,
//! `0x0E..=0x0F`, `0x24`, `0x39`, `0x8E..=0x91`, `0xA0`, `0xB2`), 84 MHz RAW10 pixel clock,
//! linear `1/16x` analog gain (`0x10..=0xF8`), and frame-sync commit (`0x01 = 0x01`) are
//! transcribed from the OmniVision OV2735 datasheet and open-source Linux V4L2 `ov2735.c` drivers.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::{
    AsyncBudgetCappedExposure, AsyncCameraControl, AsyncFrameRateVtsControl,
};
pub use lemnos_contract_camera_sensor::{
    BudgetCappedExposure, CameraControl, FrameRateVtsControl, MipiTimingError, MipiTimingMetrics,
    MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the OmniVision OV2735 (`0x3C`, 8-bit `0x78`/`0x79`).
pub const DEFAULT_ADDRESS: u8 = 0x3C;
/// Alternate 7-bit I2C address of the OmniVision OV2735 (`0x3D`, 8-bit `0x7A`/`0x7B`).
pub const ALT_ADDRESS: u8 = 0x3D;

/// Expected 16-bit product ID (`Page 0`: `0x02 = 0x27`, `0x03 = 0x35`).
pub const CHIP_ID: u16 = 0x2735;

/// Full active pixel array width (`1920`).
pub const ARRAY_WIDTH: u16 = 1_920;
/// Full active pixel array height (`1080`).
pub const ARRAY_HEIGHT: u16 = 1_080;

/// Nominal 2-lane MIPI RAW10 pixel clock rate (`84_000_000 = 256 * 15_625 * 21`).
pub const PIXEL_RATE_HZ: u32 = 84_000_000;

/// Maximum 16-bit vertical total size (`VTS`, `Page 1`: `0x0E..=0x0F`).
pub const VTS_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure (`4` lines per OV2735 datasheet).
pub const EXPOSURE_MIN: u16 = 4;
/// Required margin between `VTS` and maximum exposure in whole lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Minimum linear `1/16x` analog gain code (`0x10` = `1.0x`).
pub const AGAIN_MIN: u8 = 0x10;
/// Maximum linear `1/16x` analog gain code (`0xF8` = `15.5x`).
pub const AGAIN_MAX: u8 = 0xF8;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 5;

/// `Page 1` `FLIP_MIRROR` (`0x39`) bits.
const HFLIP_BIT: u8 = 0x01;
const VFLIP_BIT: u8 = 0x02;

/// OmniVision OV2735 paged 8-bit I2C register map (`0xFD` page select).
pub mod reg {
    /// Register bank / page selector (`0x00` = Page 0, `0x01` = Page 1).
    pub const PAGE_SELECT: u8 = 0xFD;

    /// Page 0 (system, chip ID, reset).
    pub const PAGE_SYSTEM: u8 = 0x00;
    /// Page 1 (timing, exposure, gain, flips, stream, test pattern).
    pub const PAGE_SENSOR: u8 = 0x01;

    /// Page 0: Chip ID high byte (`0x27`).
    pub const P0_CHIP_ID_HI: u8 = 0x02;
    /// Page 0: Chip ID low byte (`0x35`).
    pub const P0_CHIP_ID_LO: u8 = 0x03;
    /// Page 0: Software reset (`0x00` reset, `0x01` normal operation).
    pub const P0_SOFT_RESET: u8 = 0x20;

    /// Page 1: Frame-synchronized register commit (`0x01` = apply staged writes on next frame).
    pub const P1_SYNC_EN: u8 = 0x01;
    /// Page 1: Manual exposure lines high byte.
    pub const P1_EXPOSURE_HI: u8 = 0x03;
    /// Page 1: Manual exposure lines low byte.
    pub const P1_EXPOSURE_LO: u8 = 0x04;
    /// Page 1: Vertical blanking high byte.
    pub const P1_VBLANK_HI: u8 = 0x05;
    /// Page 1: Vertical blanking low byte.
    pub const P1_VBLANK_LO: u8 = 0x06;
    /// Page 1: Vertical total size (`VTS`) high byte.
    pub const P1_VTS_HI: u8 = 0x0E;
    /// Page 1: Vertical total size (`VTS`) low byte.
    pub const P1_VTS_LO: u8 = 0x0F;
    /// Page 1: Linear analog gain (`0x10` = `1.0x` .. `0xF8` = `15.5x` in `1/16x` steps).
    pub const P1_AGAIN: u8 = 0x24;
    /// Page 1: Mirror & flip control (`bit 0` = HFLIP, `bit 1` = VFLIP).
    pub const P1_FLIP_MIRROR: u8 = 0x39;
    /// Page 1: Output width high byte.
    pub const P1_OUT_WIDTH_HI: u8 = 0x8E;
    /// Page 1: Output width low byte.
    pub const P1_OUT_WIDTH_LO: u8 = 0x8F;
    /// Page 1: Output height high byte.
    pub const P1_OUT_HEIGHT_HI: u8 = 0x90;
    /// Page 1: Output height low byte.
    pub const P1_OUT_HEIGHT_LO: u8 = 0x91;
    /// Page 1: MIPI streaming control (`0x00` = standby, `0x01` = streaming).
    pub const P1_STREAM_CTRL: u8 = 0xA0;
    /// Page 1: Test pattern control (`0x00` = disabled, `0x01` = color bars).
    pub const P1_TEST_PATTERN: u8 = 0xB2;
}

/// One paged 8-bit register / 8-bit value pair for caller-supplied initialization tables.
///
/// Entries with `reg == reg::PAGE_SELECT` (`0xFD`) switch pages naturally during table replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 8-bit register address on the currently active page.
    pub reg: u8,
    /// 8-bit register value.
    pub val: u8,
}

impl RegVal {
    /// Creates one register-value entry.
    pub const fn new(reg: u8, val: u8) -> Self {
        Self { reg, val }
    }
}

/// Sensor RAW output format (OV2735 outputs 10-bit RAW Bayer over 2-lane MIPI CSI-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 10-bit RAW Bayer (`RAW10`).
    #[default]
    Raw10,
}

/// Built-in OV2735 test pattern modes (`Page 1`: `reg::P1_TEST_PATTERN`, `0xB2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout (`0x00`).
    #[default]
    Disabled,
    /// Standard vertical 8-bar color bars (`0x01`).
    ColorBars,
}

impl TestPattern {
    const fn reg_code(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::ColorBars => 0x01,
        }
    }
}

/// Built-in OmniVision OV2735 2-lane MIPI RAW10 operating modes (`84 MHz` pixel clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 1080p `1920x1080` @ 30.0 FPS (`HTS = 2240`, `VTS = 1250`).
    #[default]
    Fhd1920x1080Fps30,
    /// Cropped 720p `1280x720` @ 60.0 FPS (`HTS = 1750`, `VTS = 800`).
    Hd1280x720Fps60,
}

impl Mode {
    /// Returns the mode's timing and window metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Fhd1920x1080Fps30 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hts: 2_240,
                default_vts: 1_250,
                min_vts: 1_250,
                pixel_rate_hz: PIXEL_RATE_HZ,
            },
            Self::Hd1280x720Fps60 => ModeInfo {
                width: 1_280,
                height: 720,
                hts: 1_750,
                default_vts: 800,
                min_vts: 800,
                pixel_rate_hz: PIXEL_RATE_HZ,
            },
        }
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Horizontal total size (`HTS`) in pixel clocks.
    pub hts: u16,
    /// Default vertical total size (`VTS`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VTS_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
        let denom = (self.hts as u64) * 1_000_000u64;
        let lines = div_u64_by_u16(
            div_u64_by_1_000_000(num.saturating_add(denom / 2)),
            self.hts,
        );
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > VTS_MAX as u64 {
            VTS_MAX
        } else {
            lines as u16
        }
    }

    /// Converts whole exposure `lines` into microseconds using pure 32-bit chunked division.
    pub const fn lines_to_exposure_us(self, lines: u16) -> u32 {
        let rate = self.pixel_rate_hz as u64;
        if rate == 0 {
            return 0;
        }
        let num = (lines as u64) * (self.hts as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            // 84_000_000 = 256 * 15_625 * 21
            div_u64_by_u16(div_u64_by_u16(rounded >> 8, 15_625), 21)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame period in microseconds for a given vertical total size `vts`.
    pub const fn frame_period_us(self, vts: u16) -> u32 {
        self.lines_to_exposure_us(vts)
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to `[min_vts, VTS_MAX]`.
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let lines = self.exposure_us_to_lines(target_period_us);
        if lines < self.min_vts {
            self.min_vts
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - EXPOSURE_MARGIN, 4)`
    /// and never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_max = if hw_sub < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            hw_sub
        };
        let frame_us = self.frame_period_us(vts);
        let budget_us = frame_us.saturating_sub(vblank_guard_us);
        let capped_us = if desired_us < budget_us {
            desired_us
        } else {
            budget_us
        };
        let mut lines = self.exposure_us_to_lines(capped_us);
        if lines > hw_max {
            lines = hw_max;
        }
        while lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            lines
        }
    }

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us` and
    /// the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for `vts`.
    pub const fn frame_rate_hz_x10(self, vts: u16) -> u32 {
        let denom = (self.hts as u64) * (vts as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(div_u64_by_u16(num.saturating_add(denom / 2), self.hts), vts);
        if hz_x10 > u32::MAX as u64 {
            u32::MAX
        } else {
            hz_x10 as u32
        }
    }

    /// Maximum achievable frame rate in tenths of a hertz at [`min_vts`](Self::min_vts).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vts)
    }

    /// Computes `VTS` for target `fps_x10` (`Hz * 10`), clamped to `[min_vts, VTS_MAX]`.
    pub const fn vts_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
        if fps_x10 == 0 || self.hts == 0 {
            return None;
        }
        let denom = (self.hts as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), self.hts);
        let vts = if fps_x10 <= u16::MAX as u32 {
            div_u64_by_u16(step1, fps_x10 as u16)
        } else {
            div_u64_fallback(step1, fps_x10 as u64)
        };
        let min = self.min_vts as u64;
        let max = VTS_MAX as u64;
        if vts < min {
            Some(self.min_vts)
        } else if vts > max {
            Some(VTS_MAX)
        } else {
            Some(vts as u16)
        }
    }
}

const _: () = {
    let fhd = Mode::Fhd1920x1080Fps30.info();
    assert!(fhd.frame_period_us(fhd.default_vts) == 33_333);
    assert!(fhd.budget_capped_exposure_lines(fhd.default_vts, u32::MAX, 0) == 1_246);
    assert!(fhd.max_exposure_us(fhd.default_vts, 0) == 33_227);
    assert!(fhd.max_exposure_us(fhd.default_vts, 2_000) <= 31_333);
    assert!(fhd.budget_capped_exposure_lines(fhd.default_vts, 10_000, u32::MAX) == EXPOSURE_MIN);

    let hd = Mode::Hd1280x720Fps60.info();
    assert!(hd.frame_period_us(hd.default_vts) == 16_667);
    assert!(hd.budget_capped_exposure_lines(hd.default_vts, u32::MAX, 0) == 796);
    assert!(hd.max_exposure_us(hd.default_vts, 0) == 16_583);
};

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`) into the OV2735's linear `1/16x`
/// analog gain register (`0x10..=0xF8`, `1.0x..=15.5x`), rounding to nearest.
pub const fn gain_q8_to_again(gain_q8: u16) -> u8 {
    let steps = ((gain_q8 as u32) + 8) >> 4;
    if steps < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if steps > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        steps as u8
    }
}

/// Converts an OV2735 `1/16x` analog gain register (`0x10..=0xF8`) back into Q8.8 (`256` = `1.0x`).
pub const fn again_to_gain_q8(again: u8) -> u16 {
    let clamped = if again < AGAIN_MIN {
        AGAIN_MIN
    } else if again > AGAIN_MAX {
        AGAIN_MAX
    } else {
        again
    };
    (clamped as u16) << 4
}

/// Static sensor hardware configuration for [`Ov2735::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x3C` default, `0x3D` alternate).
    pub address: u8,
    /// Output RAW pixel format (`Raw10`).
    pub format: PixelFormat,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            format: PixelFormat::Raw10,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and RAW10 defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            format: PixelFormat::Raw10,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic OmniVision OV2735 2 MP 2-lane MIPI-CSI ultra-low-power camera sensor driver.
#[derive(Debug)]
pub struct Ov2735<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    active_page: Option<u8>,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    again: u8,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov2735<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Fhd1920x1080Fps30.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            active_page: None,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            again: AGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x3C`, RAW10 defaults).
    pub const fn with_default_address(bus: I) -> Self {
        Self::with_fixed_address(bus, DEFAULT_ADDRESS)
    }

    /// Creates a driver at [`ALT_ADDRESS`] (`0x3D`, RAW10 defaults).
    pub const fn with_alt_address(bus: I) -> Self {
        Self::with_fixed_address(bus, ALT_ADDRESS)
    }

    const fn with_fixed_address(bus: I, address: u8) -> Self {
        let mode = Mode::Fhd1920x1080Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address,
                format: PixelFormat::Raw10,
                hflip: false,
                vflip: false,
            },
            configured: false,
            active_page: None,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            again: AGAIN_MIN,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the configured [`PixelFormat`].
    pub const fn format(&self) -> PixelFormat {
        self.config.format
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the cached active register page, if known.
    pub const fn active_page(&self) -> Option<u8> {
        self.active_page
    }

    /// Returns the current vertical total size (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts)
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Returns the current manual exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `1/16x` analog gain code (`0x10..=0xF8`).
    pub const fn again(&self) -> u8 {
        self.again
    }

    /// Returns whether horizontal mirror is enabled.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Returns whether vertical flip is enabled.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns whether MIPI streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active [`TestPattern`].
    pub const fn test_pattern(&self) -> TestPattern {
        self.test_pattern
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> I {
        self.bus
    }

    fn clamped_exposure(&self, lines: u16) -> u16 {
        let max = self.vts.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn flip_byte(&self) -> u8 {
        let mut b = 0u8;
        if self.hflip {
            b |= HFLIP_BIT;
        }
        if self.vflip {
            b |= VFLIP_BIT;
        }
        b
    }

    const fn vblank_for(&self, vts: u16) -> u16 {
        vts.saturating_sub(self.mode.min_vts)
    }
}

impl<I> SensorTimingInfo for Ov2735<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_HZ => (24_000_000, 28, 2, 4),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.format {
            PixelFormat::Raw10 => 10,
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: self.mode.hts,
            vts: self.vts,
            active_height: self.mode.height,
            bpp,
            lanes: 2,
        }
    }
}

impl<I: I2c> Ov2735<I> {
    /// Selects Page 0 and verifies the 16-bit chip ID (`0x02 == 0x27`, `0x03 == 0x35`).
    pub fn probe(&mut self) -> Result<u16> {
        self.select_page(reg::PAGE_SYSTEM)?;
        let hi = self.read_reg_raw(reg::P0_CHIP_ID_HI)?;
        let lo = self.read_reg_raw(reg::P0_CHIP_ID_LO)?;
        let id = u16::from_be_bytes([hi, lo]);
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Probes, resets the sensor, programs output window, `VTS`/`VBLANK`, manual exposure,
    /// unity gain, flips, test pattern off, commits via `SYNC_EN`, and leaves sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.select_page(reg::PAGE_SYSTEM)?;
        self.write_reg_raw(reg::P0_SOFT_RESET, 0x00)?;
        self.configured = false;
        self.active_page = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.select_page(reg::PAGE_SYSTEM)?;
        self.write_reg_raw(reg::P0_SOFT_RESET, 0x01)?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_STREAM_CTRL, 0x00)?;
        self.write_u16_be_raw(reg::P1_OUT_WIDTH_HI, info.width)?;
        self.write_u16_be_raw(reg::P1_OUT_HEIGHT_HI, info.height)?;
        self.write_u16_be_raw(reg::P1_VBLANK_HI, self.vblank_for(self.vts))?;
        self.write_u16_be_raw(reg::P1_VTS_HI, self.vts)?;
        self.write_u16_be_raw(reg::P1_EXPOSURE_HI, self.exposure_lines)?;
        self.write_reg_raw(reg::P1_AGAIN, self.again)?;
        self.write_reg_raw(reg::P1_FLIP_MIRROR, self.flip_byte())?;
        self.write_reg_raw(reg::P1_TEST_PATTERN, TestPattern::Disabled.reg_code())?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.configured = true;
        Ok(())
    }

    /// Probes, resets, replays a caller-supplied paged register table verbatim, applies `mode`
    /// metadata and flips, commits via `SYNC_EN`, and leaves the sensor in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.select_page(reg::PAGE_SYSTEM)?;
        self.write_reg_raw(reg::P0_SOFT_RESET, 0x00)?;
        self.configured = false;
        self.active_page = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.select_page(reg::PAGE_SYSTEM)?;
        self.write_reg_raw(reg::P0_SOFT_RESET, 0x01)?;
        for entry in table {
            self.write_reg_raw(entry.reg, entry.val)?;
            if entry.reg == reg::PAGE_SELECT {
                self.active_page = Some(entry.val);
            }
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.again = AGAIN_MIN;
        self.streaming = false;
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_FLIP_MIRROR, self.flip_byte())?;
        self.write_reg_raw(reg::P1_STREAM_CTRL, 0x00)?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.configured = true;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`Page 1`: `P1_STREAM_CTRL = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_STREAM_CTRL, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Enters standby (`Page 1`: `P1_STREAM_CTRL = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_STREAM_CTRL, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`, updating `VBLANK`,
    /// `VTS`, and clamped exposure atomically via `SYNC_EN` (`0x01 = 0x01`).
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        let prev_vts = self.vts;
        let prev_exp = self.exposure_lines;
        self.vts = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let vblank = self.vblank_for(clamped);
        let res = self
            .select_page(reg::PAGE_SENSOR)
            .and_then(|()| self.write_u16_be_raw(reg::P1_VBLANK_HI, vblank))
            .and_then(|()| self.write_u16_be_raw(reg::P1_VTS_HI, clamped))
            .and_then(|()| self.write_u16_be_raw(reg::P1_EXPOSURE_HI, new_exp))
            .and_then(|()| self.write_reg_raw(reg::P1_SYNC_EN, 0x01));
        if res.is_err() {
            self.vts = prev_vts;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Adjusts `VTS` for target `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets manual exposure in whole lines (`Page 1`: `0x03..=0x04`) and commits via `SYNC_EN`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_u16_be_raw(reg::P1_EXPOSURE_HI, clamped)?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin. Returns written lines.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .mode
            .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Sets linear `1/16x` analog gain (`0x10..=0xF8`, `Page 1`: `0x24`) and commits via `SYNC_EN`.
    pub fn set_again(&mut self, again: u8) -> Result<u8> {
        let clamped = again.clamp(AGAIN_MIN, AGAIN_MAX);
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_AGAIN, clamped)?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_again(gain_q8);
        self.set_again(code)?;
        Ok(again_to_gain_q8(code))
    }

    /// Atomically updates manual exposure lines and linear analog gain via single `SYNC_EN` commit.
    pub fn set_exposure_and_gain_grouped(&mut self, lines: u16, again: u8) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = again.clamp(AGAIN_MIN, AGAIN_MAX);
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_u16_be_raw(reg::P1_EXPOSURE_HI, exp)?;
        self.write_reg_raw(reg::P1_AGAIN, gain)?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.exposure_lines = exp;
        self.again = gain;
        Ok((exp, gain))
    }

    /// Enables or disables horizontal mirror (`Page 1`: `0x39` bit 0) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .select_page(reg::PAGE_SENSOR)
            .and_then(|()| self.write_reg_raw(reg::P1_FLIP_MIRROR, self.flip_byte()))
            .and_then(|()| self.write_reg_raw(reg::P1_SYNC_EN, 0x01));
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`Page 1`: `0x39` bit 1) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self
            .select_page(reg::PAGE_SENSOR)
            .and_then(|()| self.write_reg_raw(reg::P1_FLIP_MIRROR, self.flip_byte()))
            .and_then(|()| self.write_reg_raw(reg::P1_SYNC_EN, 0x01));
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in colorbar test pattern (`Page 1`: `0xB2`) and commits via `SYNC_EN`.
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.select_page(reg::PAGE_SENSOR)?;
        self.write_reg_raw(reg::P1_TEST_PATTERN, pattern.reg_code())?;
        self.write_reg_raw(reg::P1_SYNC_EN, 0x01)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Switches to `page` (writing `0xFD`) only when the cached page differs.
    pub fn select_page(&mut self, page: u8) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_reg_raw(reg::PAGE_SELECT, page)?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Reads one 8-bit register on `page`.
    pub fn read_page_reg(&mut self, page: u8, register: u8) -> Result<u8> {
        self.select_page(page)?;
        self.read_reg_raw(register)
    }

    /// Writes one 8-bit `value` to `register` on `page`.
    pub fn write_page_reg(&mut self, page: u8, register: u8, value: u8) -> Result<()> {
        self.select_page(page)?;
        self.write_reg_raw(register, value)
    }

    fn read_reg_raw(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_reg_raw(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_u16_be_raw(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_raw(hi_reg, hi)?;
        self.write_reg_raw(hi_reg + 1, lo)
    }
}

impl<I: I2c> CameraControl for Ov2735<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov2735::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov2735::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2735::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2735::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2735::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov2735::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov2735::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov2735<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2735::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2735::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2735::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov2735<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov2735::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov2735::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov2735<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        self.select_page_async(reg::PAGE_SYSTEM).await?;
        let hi = self.read_reg_raw_async(reg::P0_CHIP_ID_HI).await?;
        let lo = self.read_reg_raw_async(reg::P0_CHIP_ID_LO).await?;
        let id = u16::from_be_bytes([hi, lo]);
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.select_page_async(reg::PAGE_SYSTEM).await?;
        self.write_reg_raw_async(reg::P0_SOFT_RESET, 0x00).await?;
        self.configured = false;
        self.active_page = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.select_page_async(reg::PAGE_SYSTEM).await?;
        self.write_reg_raw_async(reg::P0_SOFT_RESET, 0x01).await?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_STREAM_CTRL, 0x00).await?;
        self.write_u16_be_raw_async(reg::P1_OUT_WIDTH_HI, info.width)
            .await?;
        self.write_u16_be_raw_async(reg::P1_OUT_HEIGHT_HI, info.height)
            .await?;
        self.write_u16_be_raw_async(reg::P1_VBLANK_HI, self.vblank_for(self.vts))
            .await?;
        self.write_u16_be_raw_async(reg::P1_VTS_HI, self.vts)
            .await?;
        self.write_u16_be_raw_async(reg::P1_EXPOSURE_HI, self.exposure_lines)
            .await?;
        self.write_reg_raw_async(reg::P1_AGAIN, self.again).await?;
        self.write_reg_raw_async(reg::P1_FLIP_MIRROR, self.flip_byte())
            .await?;
        self.write_reg_raw_async(reg::P1_TEST_PATTERN, TestPattern::Disabled.reg_code())
            .await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`init_with_table`](Self::init_with_table).
    pub async fn init_with_table_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.select_page_async(reg::PAGE_SYSTEM).await?;
        self.write_reg_raw_async(reg::P0_SOFT_RESET, 0x00).await?;
        self.configured = false;
        self.active_page = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.select_page_async(reg::PAGE_SYSTEM).await?;
        self.write_reg_raw_async(reg::P0_SOFT_RESET, 0x01).await?;
        for entry in table {
            self.write_reg_raw_async(entry.reg, entry.val).await?;
            if entry.reg == reg::PAGE_SELECT {
                self.active_page = Some(entry.val);
            }
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.again = AGAIN_MIN;
        self.streaming = false;
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_FLIP_MIRROR, self.flip_byte())
            .await?;
        self.write_reg_raw_async(reg::P1_STREAM_CTRL, 0x00).await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_STREAM_CTRL, 0x01).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_STREAM_CTRL, 0x00).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        let prev_vts = self.vts;
        let prev_exp = self.exposure_lines;
        self.vts = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let vblank = self.vblank_for(clamped);
        let res = async {
            self.select_page_async(reg::PAGE_SENSOR).await?;
            self.write_u16_be_raw_async(reg::P1_VBLANK_HI, vblank)
                .await?;
            self.write_u16_be_raw_async(reg::P1_VTS_HI, clamped).await?;
            self.write_u16_be_raw_async(reg::P1_EXPOSURE_HI, new_exp)
                .await?;
            self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await
        }
        .await;
        if res.is_err() {
            self.vts = prev_vts;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts_async(target_vts).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_u16_be_raw_async(reg::P1_EXPOSURE_HI, clamped)
            .await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .mode
            .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_again`](Self::set_again).
    pub async fn set_again_async(&mut self, again: u8) -> Result<u8> {
        let clamped = again.clamp(AGAIN_MIN, AGAIN_MAX);
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_AGAIN, clamped).await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_again(gain_q8);
        self.set_again_async(code).await?;
        Ok(again_to_gain_q8(code))
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        again: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = again.clamp(AGAIN_MIN, AGAIN_MAX);
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_u16_be_raw_async(reg::P1_EXPOSURE_HI, exp)
            .await?;
        self.write_reg_raw_async(reg::P1_AGAIN, gain).await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.exposure_lines = exp;
        self.again = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = async {
            self.select_page_async(reg::PAGE_SENSOR).await?;
            self.write_reg_raw_async(reg::P1_FLIP_MIRROR, self.flip_byte())
                .await?;
            self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await
        }
        .await;
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = async {
            self.select_page_async(reg::PAGE_SENSOR).await?;
            self.write_reg_raw_async(reg::P1_FLIP_MIRROR, self.flip_byte())
                .await?;
            self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await
        }
        .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.select_page_async(reg::PAGE_SENSOR).await?;
        self.write_reg_raw_async(reg::P1_TEST_PATTERN, pattern.reg_code())
            .await?;
        self.write_reg_raw_async(reg::P1_SYNC_EN, 0x01).await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`select_page`](Self::select_page).
    pub async fn select_page_async(&mut self, page: u8) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_reg_raw_async(reg::PAGE_SELECT, page).await?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Async twin of [`read_page_reg`](Self::read_page_reg).
    pub async fn read_page_reg_async(&mut self, page: u8, register: u8) -> Result<u8> {
        self.select_page_async(page).await?;
        self.read_reg_raw_async(register).await
    }

    /// Async twin of [`write_page_reg`](Self::write_page_reg).
    pub async fn write_page_reg_async(&mut self, page: u8, register: u8, value: u8) -> Result<()> {
        self.select_page_async(page).await?;
        self.write_reg_raw_async(register, value).await
    }

    async fn read_reg_raw_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_reg_raw_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_u16_be_raw_async(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_raw_async(hi_reg, hi).await?;
        self.write_reg_raw_async(hi_reg + 1, lo).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov2735<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov2735::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov2735::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2735::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2735::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2735::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2735::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2735::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov2735<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2735::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2735::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2735::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov2735<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov2735::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov2735::set_vts_async(self, vts).await
    }
}

/// Exact 64-by-16 unsigned division using only 32-bit `u32` divides (zero `__udivdi3` on RV32).
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let hi = (n >> 32) as u32;
    let lo = n as u32;
    let q_hi = hi / d32;
    let r_hi = hi % d32;
    let mid = (r_hi << 16) | (lo >> 16);
    let q_mid = mid / d32;
    let r_mid = mid % d32;
    let low = (r_mid << 16) | (lo & 0xFFFF);
    let q_lo = low / d32;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// Exact division by `1_000_000 = 64 * 15_625` using only 32-bit operations.
const fn div_u64_by_1_000_000(n: u64) -> u64 {
    div_u64_by_u16(n >> 6, 15_625)
}

/// Binary restoring 64-bit unsigned division fallback for custom caller pixel rates (no `__udivdi3`).
const fn div_u64_fallback(n: u64, d: u64) -> u64 {
    if d == 0 {
        return 0;
    }
    let mut q = 0u64;
    let mut r = 0u64;
    let mut i = 64u32;
    while i > 0 {
        i -= 1;
        r = (r << 1) | ((n >> i) & 1);
        if r >= d {
            r -= d;
            q |= 1u64 << i;
        }
    }
    q
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_fps_exposure_and_linear_again_are_exact_integer() {
        let fhd = Mode::Fhd1920x1080Fps30.info();
        assert_eq!(fhd.width, ARRAY_WIDTH);
        assert_eq!(fhd.height, ARRAY_HEIGHT);
        assert_eq!(fhd.max_fps_x10(), 300);
        assert_eq!(fhd.vts_for_fps_x10(150), Some(2_500));
        assert_eq!(fhd.frame_rate_hz_x10(2_500), 150);
        assert_eq!(fhd.vts_for_fps_x10(0), None);
        // 150 lines @ 2240 / 84 MHz = 4_000 us exact
        assert_eq!(fhd.lines_to_exposure_us(150), 4_000);
        assert_eq!(fhd.exposure_us_to_lines(4_000), 150);

        let hd = Mode::Hd1280x720Fps60.info();
        assert_eq!(hd.max_fps_x10(), 600);
        assert_eq!(hd.vts_for_fps_x10(300), Some(1_600));
        assert_eq!(hd.frame_rate_hz_x10(1_600), 300);
        // 192 lines @ 1750 / 84 MHz = 4_000 us exact
        assert_eq!(hd.lines_to_exposure_us(192), 4_000);
        assert_eq!(hd.exposure_us_to_lines(4_000), 192);

        // Linear 1/16x analog gain (0x10..=0xF8)
        assert_eq!(gain_q8_to_again(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_again(256), 0x10);
        assert_eq!(gain_q8_to_again(512), 0x20);
        assert_eq!(gain_q8_to_again(1_024), 0x40);
        assert_eq!(gain_q8_to_again(u16::MAX), AGAIN_MAX);
        assert_eq!(again_to_gain_q8(0x00), 256);
        assert_eq!(again_to_gain_q8(0x10), 256);
        assert_eq!(again_to_gain_q8(0x20), 512);
        assert_eq!(again_to_gain_q8(0x40), 1_024);
        assert_eq!(again_to_gain_q8(AGAIN_MAX), 3_968);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes() {
        for mode in [Mode::Fhd1920x1080Fps30, Mode::Hd1280x720Fps60] {
            let info = mode.info();
            let vts = info.default_vts;
            let period_us = info.frame_period_us(vts);
            let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
            assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
            assert_eq!(
                info.max_exposure_us(vts, 0),
                info.lines_to_exposure_us(lines_0)
            );

            let guard_us = 1_500;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 60_000, guard_us);
            let actual_us = info.lines_to_exposure_us(lines_guarded);
            assert!(actual_us <= period_us - guard_us);
            assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

            let small_lines = info.budget_capped_exposure_lines(vts, 4_000, guard_us);
            assert_eq!(small_lines, info.exposure_us_to_lines(4_000));

            assert_eq!(
                info.budget_capped_exposure_lines(vts, 10_000, period_us + 100),
                EXPOSURE_MIN
            );
            assert_eq!(
                info.budget_capped_exposure_lines(4, 10_000, 0),
                EXPOSURE_MIN
            );
        }
    }
}
