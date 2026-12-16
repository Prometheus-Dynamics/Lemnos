//! Generic, board-agnostic SmartSens SC202CS 2 MP (`1600x1200`) monochrome global-shutter
//! 1-lane / 2-lane MIPI-CSI CMOS image sensor driver over I2C / SCCB (`0x36`, 16-bit big-endian
//! register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports full-array `1600x1200 @ 60 FPS` (`Full1600x1200Fps60`), cropped `1280x720 @ 90 FPS`
//! (`Hd1280x720Fps90`), and 2x2-binned `800x600 @ 120 FPS` (`Binned800x600Fps120`) modes across
//! 1-lane / 2-lane MIPI-CSI and `RAW8` / `RAW10` profiles, plus caller-supplied board-specific
//! initialization tables via [`Sc202cs::init_with_table`]. All exposure, `VTS`, frame-rate, and
//! coarse/fine analog + digital gain conversions use pure 32-bit chunked integer arithmetic with
//! zero floating-point codegen, zero `__udivdi3`, and zero steady-state heap allocations.
//! Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, default 7-bit I2C address (`0x36`), product ID (`0x3107`/`0x3108` =
//! `0xEB52`), mode select (`0x0100`), soft reset (`0x0103`), window/HTS/VTS registers
//! (`0x3208..=0x320F`), 2x2 binning (`0x3220`), mirror/flip control (`0x3221`: `0x06` mirror,
//! `0x60` flip), group hold (`0x3812`), 20-bit Q12.4 exposure packing (`0x3E00..=0x3E02`),
//! coarse/fine analog & digital gain (`0x3E06..=0x3E09`), and test-pattern control (`0x4501`) are
//! transcribed from the SmartSens SC202CS datasheet and open-source Linux V4L2 / `esp_cam_sensor`
//! SC202CS drivers.

#![no_std]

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

/// Default 7-bit I2C / SCCB address of the SmartSens SC202CS (`0x36`).
pub const DEFAULT_ADDRESS: u8 = 0x36;
/// Alternate 7-bit I2C / SCCB address (`0x30`).
pub const ALT_ADDRESS: u8 = 0x30;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x3107` = `0xEB`, `CHIP_ID_LO` `0x3108` = `0x52`).
pub const CHIP_ID: u16 = 0xEB52;

/// Full active pixel array width (1600).
pub const ARRAY_WIDTH: u16 = 1_600;
/// Full active pixel array height (1200).
pub const ARRAY_HEIGHT: u16 = 1_200;

/// Nominal 2-lane MIPI pixel clock in Hz (`144 MHz`).
pub const PIXEL_RATE_HZ: u32 = 144_000_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x320E`/`0x320F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum whole-line exposure.
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure in whole lines (`6`).
pub const EXPOSURE_MARGIN: u16 = 6;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// `FLIP_MIRROR` (`0x3221`) horizontal mirror bitmask.
const MIRROR_MASK: u8 = 0x06;
/// `FLIP_MIRROR` (`0x3221`) vertical flip bitmask.
const FLIP_MASK: u8 = 0x60;

/// `GROUP_HOLD` (`0x3812`) start / launch opcodes.
const GROUP_HOLD_START: u8 = 0x00;
const GROUP_HOLD_LAUNCH: u8 = 0x30;

/// SmartSens SC202CS 16-bit register map.
pub mod reg {
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// MIPI PHY lane configuration (`0x12` = 1-lane, `0x32` = 2-lane).
    pub const MIPI_LANE_CTRL: u16 = 0x3018;
    /// Product ID high byte (`0xEB`).
    pub const CHIP_ID_HI: u16 = 0x3107;
    /// Product ID low byte (`0x52`).
    pub const CHIP_ID_LO: u16 = 0x3108;
    /// Active output window width high byte.
    pub const WIN_WIDTH_HI: u16 = 0x3208;
    /// Active output window height high byte.
    pub const WIN_HEIGHT_HI: u16 = 0x320A;
    /// Horizontal total size (`HTS`) high byte.
    pub const HTS_HI: u16 = 0x320C;
    /// Vertical total size (`VTS`) high byte.
    pub const VTS_HI: u16 = 0x320E;
    /// 2x2 binning control (`0x00` = full, `0x06` = 2x2 binned).
    pub const BINNING_CTRL: u16 = 0x3220;
    /// Horizontal mirror (`0x06`) and vertical flip (`0x60`) control.
    pub const FLIP_MIRROR: u16 = 0x3221;
    /// Atomic register group hold (`0x00` hold, `0x30` launch).
    pub const GROUP_HOLD: u16 = 0x3812;
    /// Exposure high byte (bits `[3:0]` = `raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3E00;
    /// Exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3E01;
    /// Exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3E02;
    /// Coarse digital gain (`0x00` = 1x, `0x01` = 2x, `0x03` = 4x).
    pub const DIG_COARSE_GAIN: u16 = 0x3E06;
    /// Fine digital gain (`0x80` = 1.0x .. `0xFF` = 255/128x).
    pub const DIG_FINE_GAIN: u16 = 0x3E07;
    /// Coarse analog gain (`0x00` = 1x, `0x01` = 2x, `0x03` = 4x, `0x07` = 8x).
    pub const ANA_COARSE_GAIN: u16 = 0x3E08;
    /// Fine analog gain (`0x10` = 1.0x .. `0x1F` = 31/16x).
    pub const ANA_FINE_GAIN: u16 = 0x3E09;
    /// Built-in test pattern control (`0x00` off, `0x08` bars, `0x88` vertical bars).
    pub const TEST_PATTERN: u16 = 0x4501;
    /// MIPI CSI-2 data type (`0x2A` = RAW8, `0x2B` = RAW10).
    pub const MIPI_DATA_TYPE: u16 = 0x4814;
}

/// One 16-bit register / 8-bit value pair for caller-supplied initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 16-bit big-endian sensor register address.
    pub reg: u16,
    /// 8-bit register value.
    pub val: u8,
}

impl RegVal {
    /// Creates one register-value entry.
    pub const fn new(reg: u16, val: u8) -> Self {
        Self { reg, val }
    }
}

/// MIPI-CSI lane profile (`reg::MIPI_LANE_CTRL`, `0x3018`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneConfig {
    /// 1-lane MIPI-CSI (`0x12`).
    OneLane,
    /// 2-lane MIPI-CSI (`0x32`).
    #[default]
    TwoLane,
}

impl LaneConfig {
    const fn reg_code(self) -> u8 {
        match self {
            Self::OneLane => 0x12,
            Self::TwoLane => 0x32,
        }
    }
}

/// Pixel bit depth (`reg::MIPI_DATA_TYPE`, `0x4814`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelDepth {
    /// 8-bit RAW8 (`0x2A`).
    Raw8,
    /// 10-bit RAW10 (`0x2B`).
    #[default]
    Raw10,
}

impl PixelDepth {
    const fn csi_dt(self) -> u8 {
        match self {
            Self::Raw8 => 0x2A,
            Self::Raw10 => 0x2B,
        }
    }
}

/// Built-in SmartSens SC202CS global-shutter operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1600 x 1200` @ 60.0 FPS (`144 MHz`, `HTS = 1920`, `VTS = 1250`).
    #[default]
    Full1600x1200Fps60,
    /// Cropped `1280 x 720` @ 90.0 FPS (`144 MHz`, `HTS = 2000`, `VTS = 800`).
    Hd1280x720Fps90,
    /// 2x2-binned `800 x 600` @ 120.0 FPS (`144 MHz`, `HTS = 1920`, `VTS = 625`).
    Binned800x600Fps120,
}

impl Mode {
    /// Returns the mode's resolution and pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1600x1200Fps60 => ModeInfo {
                width: 1_600,
                height: 1_200,
                hts: 1_920,
                default_vts: 1_250,
                min_vts: 1_250,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_reg: 0x00,
            },
            Self::Hd1280x720Fps90 => ModeInfo {
                width: 1_280,
                height: 720,
                hts: 2_000,
                default_vts: 800,
                min_vts: 800,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_reg: 0x00,
            },
            Self::Binned800x600Fps120 => ModeInfo {
                width: 800,
                height: 600,
                hts: 1_920,
                default_vts: 625,
                min_vts: 625,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_reg: 0x06,
            },
        }
    }
}

/// Active mode geometry and timing parameters used for pure-integer exposure & FPS math.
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
    /// `BINNING_CTRL` (`0x3220`) register value (`0x00` full, `0x06` 2x2 binned).
    pub binning_reg: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VTS_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            let num = (exposure_us as u64) * 144u64;
            div_u64_by_u16(num.saturating_add((self.hts as u64) / 2), self.hts)
        } else {
            let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
            let denom = (self.hts as u64) * 1_000_000u64;
            div_u64_by_u16(
                div_u64_by_1_000_000(num.saturating_add(denom / 2)),
                self.hts,
            )
        };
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(72), 144)
        } else {
            let num = (lines as u64) * (self.hts as u64) * 1_000_000u64;
            div_u64_fallback(num.saturating_add(rate / 2), rate)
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
        } else if lines > VTS_MAX {
            VTS_MAX
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `VTS_MAX`.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - EXPOSURE_MARGIN, 1)`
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

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `600` = `60.0 fps`) for `vts`.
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
    let full = Mode::Full1600x1200Fps60.info();
    assert!(full.frame_period_us(full.default_vts) == 16_667);
    assert!(full.budget_capped_exposure_lines(full.default_vts, u32::MAX, 0) == 1_244);
    assert!(full.max_exposure_us(full.default_vts, 0) == 16_587);
    assert!(full.max_exposure_us(full.default_vts, 1_500) <= 15_167);
    assert!(full.budget_capped_exposure_lines(full.default_vts, 10_000, u32::MAX) == EXPOSURE_MIN);

    let hd = Mode::Hd1280x720Fps90.info();
    assert!(hd.frame_period_us(hd.default_vts) == 11_111);
    assert!(hd.max_exposure_us(hd.default_vts, 0) == 11_028);

    let bin = Mode::Binned800x600Fps120.info();
    assert!(bin.frame_period_us(bin.default_vts) == 8_333);
    assert!(bin.budget_capped_exposure_lines(bin.default_vts, u32::MAX, 0) == 619);
    assert!(bin.max_exposure_us(bin.default_vts, 0) == 8_253);
};

/// Built-in SmartSens pattern generator modes (`reg::TEST_PATTERN`, `0x4501`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout (`0x00`).
    #[default]
    Disabled,
    /// Gray / color bars (`0x08`).
    Bars,
    /// Vertical bars / high-contrast test pattern (`0x88`).
    VerticalBars,
}

impl TestPattern {
    const fn reg_value(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::Bars => 0x08,
            Self::VerticalBars => 0x88,
        }
    }
}

/// Packed SmartSens SC202CS coarse/fine analog and digital gain register values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GainRegs {
    /// `ANA_COARSE_GAIN` (`0x3E08`): `0x00` (1x), `0x01` (2x), `0x03` (4x), `0x07` (8x).
    pub ana_coarse: u8,
    /// `ANA_FINE_GAIN` (`0x3E09`): `0x10..=0x1F` (`1.0x..=1.9375x` in `1/16x` steps).
    pub ana_fine: u8,
    /// `DIG_COARSE_GAIN` (`0x3E06`): `0x00` (1x), `0x01` (2x), `0x03` (4x).
    pub dig_coarse: u8,
    /// `DIG_FINE_GAIN` (`0x3E07`): `0x80..=0xFF` (`1.0x..=1.992x` in `1/128x` steps).
    pub dig_fine: u8,
}

impl GainRegs {
    /// Unity 1.0x gain registers.
    pub const UNITY: Self = Self {
        ana_coarse: 0x00,
        ana_fine: 0x10,
        dig_coarse: 0x00,
        dig_fine: 0x80,
    };

    /// Computes effective combined gain in Q8.8 (`256` = `1.0x`) using pure 32-bit integer math.
    pub const fn to_gain_q8(self) -> u16 {
        let ana_mult: u32 = match self.ana_coarse {
            0x00 => 1,
            0x01 => 2,
            0x03 => 4,
            _ => 8,
        };
        let dig_mult: u32 = match self.dig_coarse {
            0x00 => 1,
            0x01 => 2,
            _ => 4,
        };
        let num = ana_mult * (self.ana_fine as u32) * dig_mult * (self.dig_fine as u32);
        let q8 = (num + 4) >> 3;
        if q8 > u16::MAX as u32 {
            u16::MAX
        } else {
            q8 as u16
        }
    }
}

impl Default for GainRegs {
    fn default() -> Self {
        Self::UNITY
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into SC202CS
/// coarse/fine analog (`1x..15.5x`) plus digital (`1x..7.97x`) gain registers using pure 32-bit
/// integer arithmetic (zero floats).
pub const fn gain_q8_to_regs(gain_q8: u16) -> GainRegs {
    if gain_q8 <= 256 {
        return GainRegs::UNITY;
    }
    let target = gain_q8 as u32;
    if target < 3_968 {
        let mut oct: u32 = 0;
        let mut base: u32 = 256;
        while oct < 3 && (base << 1) <= target {
            oct += 1;
            base <<= 1;
        }
        let ana_coarse = ((1u32 << oct) - 1) as u8;
        let fine = ((target << 4) + (base >> 1)) / base;
        let ana_fine = if fine < 0x10 {
            0x10
        } else if fine > 0x1F {
            0x1F
        } else {
            fine as u8
        };
        return GainRegs {
            ana_coarse,
            ana_fine,
            dig_coarse: 0x00,
            dig_fine: 0x80,
        };
    }

    let mut dig_oct: u32 = 0;
    let mut base: u32 = 3_968;
    while dig_oct < 2 && (base << 1) <= target {
        dig_oct += 1;
        base <<= 1;
    }
    let dig_coarse = ((1u32 << dig_oct) - 1) as u8;
    let dfine = ((target << 7) + (base >> 1)) / base;
    let dig_fine = if dfine < 0x80 {
        0x80
    } else if dfine > 0xFF {
        0xFF
    } else {
        dfine as u8
    };
    GainRegs {
        ana_coarse: 0x07,
        ana_fine: 0x1F,
        dig_coarse,
        dig_fine,
    }
}

/// Packs whole exposure `lines` into the 3-byte Q12.4 (`0x3E00..=0x3E02`) register payload.
pub const fn pack_exposure_lines(lines: u16) -> [u8; 3] {
    let raw = (lines as u32) << 4;
    [
        ((raw >> 16) & 0x0F) as u8,
        ((raw >> 8) & 0xFF) as u8,
        (raw & 0xFF) as u8,
    ]
}

/// Static sensor configuration for [`Sc202cs::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (`0x36` default).
    pub address: u8,
    /// MIPI-CSI lane count (`OneLane` or `TwoLane`).
    pub lanes: LaneConfig,
    /// Output pixel bit depth (`Raw8` or `Raw10`).
    pub depth: PixelDepth,
    /// Initial horizontal mirror state.
    pub hflip: bool,
    /// Initial vertical flip state.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            lanes: LaneConfig::TwoLane,
            depth: PixelDepth::Raw10,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address`.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: LaneConfig::TwoLane,
            depth: PixelDepth::Raw10,
            hflip: false,
            vflip: false,
        }
    }

    /// Selects 1-lane or 2-lane MIPI-CSI output.
    pub const fn with_lanes(mut self, lanes: LaneConfig) -> Self {
        self.lanes = lanes;
        self
    }

    /// Selects 8-bit or 10-bit RAW output.
    pub const fn with_depth(mut self, depth: PixelDepth) -> Self {
        self.depth = depth;
        self
    }

    /// Sets initial horizontal mirror and vertical flip state.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic SmartSens SC202CS 2 MP monochrome global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Sc202cs<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gains: GainRegs,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Sc202cs<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1600x1200Fps60.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gains: GainRegs::UNITY,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x36`) with 2-lane RAW10 defaults.
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1600x1200Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                lanes: LaneConfig::TwoLane,
                depth: PixelDepth::Raw10,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gains: GainRegs::UNITY,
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

    /// Returns the configured [`LaneConfig`].
    pub const fn lanes(&self) -> LaneConfig {
        self.config.lanes
    }

    /// Returns the configured [`PixelDepth`].
    pub const fn depth(&self) -> PixelDepth {
        self.config.depth
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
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

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current analog and digital gain register settings.
    pub const fn gains(&self) -> GainRegs {
        self.gains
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

    const fn flip_mirror_byte(&self) -> u8 {
        let mut v = 0u8;
        if self.hflip {
            v |= MIRROR_MASK;
        }
        if self.vflip {
            v |= FLIP_MASK;
        }
        v
    }
}

impl<I> SensorTimingInfo for Sc202cs<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_HZ => (24_000_000, 36, 2, 3),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.depth {
            PixelDepth::Raw8 => 8,
            PixelDepth::Raw10 => 10,
        };
        let lanes = match self.config.lanes {
            LaneConfig::OneLane => 1,
            LaneConfig::TwoLane => 2,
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
            lanes,
        }
    }
}

impl<I: I2c> Sc202cs<I> {
    /// Reads the 16-bit product ID (`0x3107`/`0x3108`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes `0x3107`/`0x3108`, returning `Status::NO_DEVICE` if not [`CHIP_ID`] (`0xEB52`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x0103 = 0x01`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.configured = false;
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, programs lane profile, bit depth, window/HTS/VTS/binning, flips,
    /// default exposure, and unity gain while remaining in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info();
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.write_reg(reg::MIPI_LANE_CTRL, self.config.lanes.reg_code())?;
        self.write_reg(reg::MIPI_DATA_TYPE, self.config.depth.csi_dt())?;
        self.write_u16_be(reg::WIN_WIDTH_HI, info.width)?;
        self.write_u16_be(reg::WIN_HEIGHT_HI, info.height)?;
        self.write_u16_be(reg::HTS_HI, info.hts)?;
        self.write_u16_be(reg::VTS_HI, info.default_vts)?;
        self.write_reg(reg::BINNING_CTRL, info.binning_reg)?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gains = GainRegs::UNITY;
        self.write_reg(reg::FLIP_MIRROR, self.flip_mirror_byte())?;
        self.write_exposure_raw(self.exposure_lines)?;
        self.write_gains_raw(self.gains)?;
        self.write_reg(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())?;
        self.configured = true;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied register table verbatim, and records `mode`.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_table(table)?;
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gains = GainRegs::UNITY;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`0x0100 = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming into standby (`0x0100 = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`, re-clamping exposure if needed.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_be(reg::VTS_HI, clamped)?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_exposure_raw(exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts `VTS` for target `fps_x10` (`Hz * 10`, e.g. `600` = `60.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets exposure in whole lines, clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_exposure_raw(clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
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

    /// Writes explicit coarse/fine analog and digital gain registers.
    pub fn set_gain_regs(&mut self, gains: GainRegs) -> Result<GainRegs> {
        self.write_gains_raw(gains)?;
        self.gains = gains;
        Ok(gains)
    }

    /// Sets combined analog/digital gain from Q8.8 (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        self.set_gain_regs(regs)?;
        Ok(regs.to_gain_q8())
    }

    /// Atomically updates exposure and gain on the next frame boundary via `GROUP_HOLD` (`0x3812`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gains: GainRegs,
    ) -> Result<(u16, GainRegs)> {
        let exp = self.clamped_exposure(lines);
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)?;
        self.write_exposure_raw(exp)?;
        self.write_gains_raw(gains)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)?;
        self.exposure_lines = exp;
        self.gains = gains;
        Ok((exp, gains))
    }

    /// Enables or disables horizontal mirror (`0x3221` `0x06`) with rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg(reg::FLIP_MIRROR, self.flip_mirror_byte()) {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables vertical flip (`0x3221` `0x60`) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg(reg::FLIP_MIRROR, self.flip_mirror_byte()) {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables the built-in test pattern generator (`0x4501`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN, pattern.reg_value())?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register at 16-bit big-endian `register`.
    pub fn read_reg(&mut self, register: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to 16-bit big-endian `register`.
    pub fn write_reg(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .map_err(i2c_status)
    }

    /// Replays a slice of register-value writes in order.
    pub fn write_table(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        Ok(())
    }

    fn write_u16_be(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_register, hi)?;
        self.write_reg(hi_register + 1, lo)
    }

    fn write_exposure_raw(&mut self, lines: u16) -> Result<()> {
        let [b0, b1, b2] = pack_exposure_lines(lines);
        self.write_reg(reg::EXPOSURE_HI, b0)?;
        self.write_reg(reg::EXPOSURE_MID, b1)?;
        self.write_reg(reg::EXPOSURE_LO, b2)
    }

    fn write_gains_raw(&mut self, gains: GainRegs) -> Result<()> {
        self.write_reg(reg::DIG_COARSE_GAIN, gains.dig_coarse)?;
        self.write_reg(reg::DIG_FINE_GAIN, gains.dig_fine)?;
        self.write_reg(reg::ANA_COARSE_GAIN, gains.ana_coarse)?;
        self.write_reg(reg::ANA_FINE_GAIN, gains.ana_fine)
    }
}

impl<I: I2c> CameraControl for Sc202cs<I> {
    fn stream_on(&mut self) -> Result<()> {
        Sc202cs::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Sc202cs::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Sc202cs::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Sc202cs::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Sc202cs::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Sc202cs::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Sc202cs::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Sc202cs<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc202cs::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc202cs::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc202cs::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Sc202cs<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc202cs::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Sc202cs::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Sc202cs<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.configured = false;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        let info = mode.info();
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.write_reg_async(reg::MIPI_LANE_CTRL, self.config.lanes.reg_code())
            .await?;
        self.write_reg_async(reg::MIPI_DATA_TYPE, self.config.depth.csi_dt())
            .await?;
        self.write_u16_be_async(reg::WIN_WIDTH_HI, info.width)
            .await?;
        self.write_u16_be_async(reg::WIN_HEIGHT_HI, info.height)
            .await?;
        self.write_u16_be_async(reg::HTS_HI, info.hts).await?;
        self.write_u16_be_async(reg::VTS_HI, info.default_vts)
            .await?;
        self.write_reg_async(reg::BINNING_CTRL, info.binning_reg)
            .await?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gains = GainRegs::UNITY;
        self.write_reg_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await?;
        self.write_exposure_raw_async(self.exposure_lines).await?;
        self.write_gains_raw_async(self.gains).await?;
        self.write_reg_async(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())
            .await?;
        self.configured = true;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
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
        self.soft_reset_async(delay).await?;
        self.write_table_async(table).await?;
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gains = GainRegs::UNITY;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE_SELECT, 0x01).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_be_async(reg::VTS_HI, clamped).await?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_exposure_raw_async(exp).await?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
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
        self.write_exposure_raw_async(clamped).await?;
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

    /// Async twin of [`set_gain_regs`](Self::set_gain_regs).
    pub async fn set_gain_regs_async(&mut self, gains: GainRegs) -> Result<GainRegs> {
        self.write_gains_raw_async(gains).await?;
        self.gains = gains;
        Ok(gains)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        self.set_gain_regs_async(regs).await?;
        Ok(regs.to_gain_q8())
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gains: GainRegs,
    ) -> Result<(u16, GainRegs)> {
        let exp = self.clamped_exposure(lines);
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
            .await?;
        self.write_exposure_raw_async(exp).await?;
        self.write_gains_raw_async(gains).await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
            .await?;
        self.exposure_lines = exp;
        self.gains = gains;
        Ok((exp, gains))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self
            .write_reg_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await
        {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self
            .write_reg_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await
        {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::TEST_PATTERN, pattern.reg_value())
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`write_table`](Self::write_table).
    pub async fn write_table_async(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        Ok(())
    }

    async fn write_u16_be_async(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_register, hi).await?;
        self.write_reg_async(hi_register + 1, lo).await
    }

    async fn write_exposure_raw_async(&mut self, lines: u16) -> Result<()> {
        let [b0, b1, b2] = pack_exposure_lines(lines);
        self.write_reg_async(reg::EXPOSURE_HI, b0).await?;
        self.write_reg_async(reg::EXPOSURE_MID, b1).await?;
        self.write_reg_async(reg::EXPOSURE_LO, b2).await
    }

    async fn write_gains_raw_async(&mut self, gains: GainRegs) -> Result<()> {
        self.write_reg_async(reg::DIG_COARSE_GAIN, gains.dig_coarse)
            .await?;
        self.write_reg_async(reg::DIG_FINE_GAIN, gains.dig_fine)
            .await?;
        self.write_reg_async(reg::ANA_COARSE_GAIN, gains.ana_coarse)
            .await?;
        self.write_reg_async(reg::ANA_FINE_GAIN, gains.ana_fine)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Sc202cs<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Sc202cs::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Sc202cs::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Sc202cs::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Sc202cs::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Sc202cs::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Sc202cs::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Sc202cs::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Sc202cs<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc202cs::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc202cs::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc202cs::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Sc202cs<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc202cs::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Sc202cs::set_vts_async(self, vts).await
    }
}

/// Pure 32-bit chunked division of a `u64` by a non-zero `u16` (zero `__udivdi3` on RV32).
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    let w3 = ((n >> 48) & 0xFFFF) as u32;
    let w2 = ((n >> 32) & 0xFFFF) as u32;
    let w1 = ((n >> 16) & 0xFFFF) as u32;
    let w0 = (n & 0xFFFF) as u32;

    let q3 = w3 / d32;
    let r3 = w3 % d32;

    let cur2 = (r3 << 16) | w2;
    let q2 = cur2 / d32;
    let r2 = cur2 % d32;

    let cur1 = (r2 << 16) | w1;
    let q1 = cur1 / d32;
    let r1 = cur1 % d32;

    let cur0 = (r1 << 16) | w0;
    let q0 = cur0 / d32;

    ((q3 as u64) << 48) | ((q2 as u64) << 32) | ((q1 as u64) << 16) | (q0 as u64)
}

/// Pure 32-bit division by `1_000_000 = 64 * 15_625`.
const fn div_u64_by_1_000_000(n: u64) -> u64 {
    div_u64_by_u16(n >> 6, 15_625)
}

/// Binary restoring division for rare custom divisors > `u16::MAX` (zero `__udivdi3`).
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
    fn mode_fps_exposure_and_gains_are_exact_integer() {
        let full = Mode::Full1600x1200Fps60.info();
        assert_eq!(full.max_fps_x10(), 600);
        assert_eq!(full.vts_for_fps_x10(300), Some(2_500));
        assert_eq!(full.frame_rate_hz_x10(2_500), 300);
        assert_eq!(full.vts_for_fps_x10(0), None);
        assert_eq!(full.lines_to_exposure_us(300), 4_000);
        assert_eq!(full.exposure_us_to_lines(4_000), 300);

        let hd = Mode::Hd1280x720Fps90.info();
        assert_eq!(hd.max_fps_x10(), 900);

        let bin = Mode::Binned800x600Fps120.info();
        assert_eq!(bin.max_fps_x10(), 1_200);

        assert_eq!(gain_q8_to_regs(0), GainRegs::UNITY);
        assert_eq!(gain_q8_to_regs(256), GainRegs::UNITY);
        let g2 = gain_q8_to_regs(512);
        assert_eq!(g2.to_gain_q8(), 512);
        let g32 = gain_q8_to_regs(8_192);
        assert_eq!((g32.ana_coarse, g32.ana_fine), (0x07, 0x1F));
        assert!(g32.dig_coarse >= 0x01);
        assert!((8_100..=8_280).contains(&g32.to_gain_q8()));

        assert_eq!(pack_exposure_lines(0x012C), [0x00, 0x12, 0xC0]);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes() {
        for mode in [
            Mode::Full1600x1200Fps60,
            Mode::Hd1280x720Fps90,
            Mode::Binned800x600Fps120,
        ] {
            let info = mode.info();
            let vts = info.default_vts;
            let period_us = info.frame_period_us(vts);
            let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
            assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
            assert_eq!(
                info.max_exposure_us(vts, 0),
                info.lines_to_exposure_us(lines_0)
            );

            let guard_us = 1_000;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 50_000, guard_us);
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
                info.budget_capped_exposure_lines(2, 10_000, 0),
                EXPOSURE_MIN
            );
        }
    }
}
