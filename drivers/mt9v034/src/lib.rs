//! Generic, board-agnostic onsemi / Aptina MT9V034 WVGA (`752x480`) monochrome / HDR
//! global-shutter parallel CMOS image sensor driver over I2C (`0x48` / `0x4C` / `0x58` / `0x5C`,
//! 8-bit register addresses and 16-bit big-endian register values).
//!
//! Status: `untested on board`.
//!
//! Supports full-array `752x480` WVGA, centered `640x480` VGA crop, 2x2-binned `376x240`, and
//! 4x4-binned `188x120` operating modes, master free-run vs external snapshot trigger mode,
//! HDR toggle, LED strobe output control, manual vs automatic exposure/gain (`AEC`/`AGC`),
//! horizontal/vertical flips, built-in test patterns, and caller-supplied initialization tables
//! via [`Mt9v034::init_with_table`]. All exposure, VTS, frame-rate, and analog-gain conversions
//! use pure 32-bit chunked integer arithmetic with zero floating-point codegen, zero `__udivdi3`,
//! and zero steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, 16-bit big-endian word layout, `CHIP_VERSION` (`0x00` = `0x1324`),
//! `CHIP_CONTROL` (`0x07`), `TOTAL_SHUTTER_WIDTH_A` (`0x0B`), `RESET` (`0x0C`), `READ_MODE_A`
//! (`0x0D`), `ANALOG_GAIN_A` (`0x35`, `16..=64` linear `1.0x..=4.0x`), `TEST_PATTERN` (`0x7F`),
//! and `AEC_AGC_ENABLE` (`0xAF`) are transcribed from the onsemi MT9V034 Datasheet (Rev. D) and
//! Linux `drivers/media/i2c/mt9v032.c`.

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

/// Default 7-bit I2C address (`S_CTRL_ADR1 = 0, S_CTRL_ADR0 = 0`; 8-bit `0x90`/`0x91`).
pub const DEFAULT_ADDRESS: u8 = 0x48;
/// Alternate 7-bit I2C address (`S_CTRL_ADR1 = 0, S_CTRL_ADR0 = 1`; 8-bit `0x98`/`0x99`).
pub const ALT_ADDRESS_1: u8 = 0x4C;
/// Alternate 7-bit I2C address (`S_CTRL_ADR1 = 1, S_CTRL_ADR0 = 0`; 8-bit `0xB0`/`0xB1`).
pub const ALT_ADDRESS_2: u8 = 0x58;
/// Alternate 7-bit I2C address (`S_CTRL_ADR1 = 1, S_CTRL_ADR0 = 1`; 8-bit `0xB8`/`0xB9`).
pub const ALT_ADDRESS_3: u8 = 0x5C;

/// Expected 16-bit `CHIP_VERSION` (`0x00`) value for MT9V034 silicon.
pub const CHIP_ID: u16 = 0x1324;

/// Active pixel array width (`752`).
pub const ARRAY_WIDTH: u16 = 752;
/// Active pixel array height (`480`).
pub const ARRAY_HEIGHT: u16 = 480;
/// Active array minimum column start (`1`).
pub const ARRAY_COL_START: u16 = 1;
/// Active array minimum row start (`4`).
pub const ARRAY_ROW_START: u16 = 4;

/// Nominal master / pixel clock rate in Hz (`26.6 MHz = 64 * 3_125 * 133`).
pub const PIXEL_RATE_26_6MHZ_HZ: u32 = 26_600_000;
/// Alternate 24 MHz pixel clock rate in Hz (`24.0 MHz = 256 * 15_625 * 6`).
pub const PIXEL_RATE_24MHZ_HZ: u32 = 24_000_000;

/// Default horizontal blanking (`HORIZONTAL_BLANKING_A`, `0x05`).
pub const DEFAULT_HBLANK: u16 = 94;
/// Minimum horizontal blanking in pixel clocks.
pub const MIN_HBLANK: u16 = 61;
/// Default vertical blanking (`VERTICAL_BLANKING_A`, `0x06`).
pub const DEFAULT_VBLANK: u16 = 45;
/// Minimum vertical blanking in lines.
pub const MIN_VBLANK: u16 = 4;
/// Maximum vertical blanking in lines (`32_288`, datasheet limit).
pub const MAX_VBLANK: u16 = 32_288;

/// Minimum coarse shutter width in lines (`TOTAL_SHUTTER_WIDTH_A`, `0x0B`).
pub const EXPOSURE_MIN: u16 = 1;
/// Maximum coarse shutter width in lines (`32_765`, datasheet limit).
pub const EXPOSURE_MAX: u16 = 32_765;
/// Hardware exposure margin below vertical total lines (`max_exposure = vts - EXPOSURE_MARGIN`).
pub const EXPOSURE_MARGIN: u16 = 2;

/// Minimum `ANALOG_GAIN_A` register code (`16` = `1.0x`).
pub const AGAIN_MIN: u16 = 16;
/// Maximum `ANALOG_GAIN_A` register code (`64` = `4.0x`).
pub const AGAIN_MAX: u16 = 64;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// onsemi MT9V034 8-bit register map (16-bit big-endian values; Datasheet Rev. D).
pub mod reg {
    /// Chip version / model ID (`0x1324`).
    pub const CHIP_VERSION: u8 = 0x00;
    /// Context A window column start (`1..=752`).
    pub const COLUMN_START_A: u8 = 0x01;
    /// Context A window row start (`4..=482`).
    pub const ROW_START_A: u8 = 0x02;
    /// Context A window height in active rows (`1..=480`).
    pub const WINDOW_HEIGHT_A: u8 = 0x03;
    /// Context A window width in active columns (`1..=752`).
    pub const WINDOW_WIDTH_A: u8 = 0x04;
    /// Context A horizontal blanking in pixel clocks.
    pub const HORIZONTAL_BLANKING_A: u8 = 0x05;
    /// Context A vertical blanking in lines.
    pub const VERTICAL_BLANKING_A: u8 = 0x06;
    /// Chip control (scan mode, parallel output enable, simultaneous readout).
    pub const CHIP_CONTROL: u8 = 0x07;
    /// Context A coarse shutter width (exposure) in whole lines.
    pub const TOTAL_SHUTTER_WIDTH_A: u8 = 0x0B;
    /// Soft reset (`bit 0` digital reset, `bit 1` AEC/AGC reset).
    pub const RESET: u8 = 0x0C;
    /// Context A read mode (row/column binning, HFLIP, VFLIP).
    pub const READ_MODE_A: u8 = 0x0D;
    /// Sensor type & HDR enable (`bit 0` Context A HDR).
    pub const SENSOR_TYPE_HDR: u8 = 0x0F;
    /// LED / flash strobe output control (`bit 0` disable, `bit 1` invert).
    pub const LED_OUT_CONTROL: u8 = 0x1B;
    /// Recommended core tuning register (`0x03D5` for Context A).
    pub const RESERVED_CORE_20: u8 = 0x20;
    /// Context A analog gain (`16..=64` linear `1.0x..=4.0x`).
    pub const ANALOG_GAIN_A: u8 = 0x35;
    /// Row noise correction control (`0x0001` enable, `0x0000` disable).
    pub const ROW_NOISE_CORR_CONTROL: u8 = 0x70;
    /// Digital test pattern control (`bit 13` enable, `bits [12:11]` pattern, `[9:0]` data).
    pub const TEST_PATTERN: u8 = 0x7F;
    /// Automatic exposure and gain control enable (`bit 0` AEC A, `bit 1` AGC A).
    pub const AEC_AGC_ENABLE: u8 = 0xAF;
    /// Register lock (`0xBEEF` unlocked, `0xDEAD` locked).
    pub const REG_LOCK: u8 = 0xFE;

    /// `CHIP_CONTROL` master (free-running) scan mode (`bits [4:3] = 01`).
    pub const CHIP_CTRL_MASTER: u16 = 0x0008;
    /// `CHIP_CONTROL` snapshot (external hardware trigger) scan mode (`bits [4:3] = 11`).
    pub const CHIP_CTRL_SNAPSHOT: u16 = 0x0018;
    /// `CHIP_CONTROL` parallel data output enable (`bit 7`).
    pub const CHIP_CTRL_PARALLEL_OUT: u16 = 1 << 7;
    /// `CHIP_CONTROL` simultaneous expose + readout enable (`bit 8`).
    pub const CHIP_CTRL_SIMULTANEOUS: u16 = 1 << 8;

    /// `RESET` digital logic + register soft reset (`bit 0`).
    pub const RESET_SOFT: u16 = 1 << 0;
    /// `RESET` AEC/AGC logic reset (`bit 1`).
    pub const RESET_AEC_AGC: u16 = 1 << 1;

    /// `READ_MODE_A` vertical flip (`bit 4`, row flip).
    pub const READ_MODE_VFLIP: u16 = 1 << 4;
    /// `READ_MODE_A` horizontal mirror (`bit 5`, column flip).
    pub const READ_MODE_HFLIP: u16 = 1 << 5;
    /// `READ_MODE_A` 2x2 binning (`row_bin = 1 | col_bin = 1`).
    pub const READ_MODE_BIN2X2: u16 = 0x0005;
    /// `READ_MODE_A` 4x4 binning (`row_bin = 2 | col_bin = 2`).
    pub const READ_MODE_BIN4X4: u16 = 0x000A;

    /// `SENSOR_TYPE_HDR` Context A HDR enable bit (`bit 0`).
    pub const HDR_ENABLE_A: u16 = 1 << 0;

    /// `LED_OUT_CONTROL` disable output bit (`bit 0`).
    pub const LED_OUT_DISABLE: u16 = 1 << 0;
    /// `LED_OUT_CONTROL` invert polarity bit (`bit 1`).
    pub const LED_OUT_INVERT: u16 = 1 << 1;

    /// `TEST_PATTERN` enable bit (`bit 13`).
    pub const TEST_PATTERN_ENABLE: u16 = 1 << 13;

    /// `AEC_AGC_ENABLE` Context A AEC enable (`bit 0`).
    pub const AEC_ENABLE_A: u16 = 1 << 0;
    /// `AEC_AGC_ENABLE` Context A AGC enable (`bit 1`).
    pub const AGC_ENABLE_A: u16 = 1 << 1;

    /// `REG_LOCK` unlock magic word.
    pub const REG_UNLOCK_WORD: u16 = 0xBEEF;
}

/// One 8-bit register address / 16-bit value entry for initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal16 {
    /// 8-bit sensor register address.
    pub reg: u8,
    /// 16-bit big-endian register value.
    pub val: u16,
}

impl RegVal16 {
    /// Creates one register-value entry.
    pub const fn new(reg: u8, val: u16) -> Self {
        Self { reg, val }
    }
}

/// Frame acquisition trigger mode (`reg::CHIP_CONTROL`, `0x07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// Master free-running continuous readout.
    #[default]
    Master,
    /// External hardware trigger / snapshot capture mode.
    Snapshot,
}

/// Built-in digital test patterns (`reg::TEST_PATTERN`, `0x7F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout.
    #[default]
    Disabled,
    /// Constant 10-bit digital test value (`0..=1023`).
    Constant(u16),
    /// Vertical gray shade ramp.
    VerticalShade,
    /// Horizontal gray shade ramp.
    HorizontalShade,
    /// Diagonal gray shade ramp.
    DiagonalShade,
}

impl TestPattern {
    /// Encodes this pattern into a `TEST_PATTERN` (`0x7F`) register word.
    pub const fn encode(self) -> u16 {
        match self {
            Self::Disabled => 0x0000,
            Self::Constant(val) => reg::TEST_PATTERN_ENABLE | (val & 0x03FF),
            Self::VerticalShade => reg::TEST_PATTERN_ENABLE | 0x0800,
            Self::HorizontalShade => reg::TEST_PATTERN_ENABLE | 0x1000,
            Self::DiagonalShade => reg::TEST_PATTERN_ENABLE | 0x1800,
        }
    }
}

/// Built-in MT9V034 global-shutter operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full WVGA `752x480` @ 59.9 FPS (26.6 MHz pixel rate, `HTS = 846`, `VTS = 525`).
    #[default]
    Wvga752x480,
    /// Centered VGA `640x480` crop @ 69.0 FPS (26.6 MHz pixel rate, `HTS = 734`, `VTS = 525`).
    Vga640x480,
    /// 2x2-binned `376x240` @ 198.6 FPS (26.6 MHz pixel rate, `HTS = 470`, `VTS = 285`).
    Binned376x240,
    /// 4x4-binned `188x120` @ 571.7 FPS (26.6 MHz pixel rate, `HTS = 282`, `VTS = 165`).
    Binned188x120,
}

impl Mode {
    /// Returns the mode's timing and window metadata at `pixel_rate_hz`.
    pub const fn info_with_clock(self, pixel_rate_hz: u32) -> ModeInfo {
        match self {
            Self::Wvga752x480 => ModeInfo {
                output_width: 752,
                output_height: 480,
                col_start: ARRAY_COL_START,
                row_start: ARRAY_ROW_START,
                window_width: 752,
                window_height: 480,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                read_mode_base: 0x0000,
            },
            Self::Vga640x480 => ModeInfo {
                output_width: 640,
                output_height: 480,
                col_start: ARRAY_COL_START + ((ARRAY_WIDTH - 640) / 2),
                row_start: ARRAY_ROW_START,
                window_width: 640,
                window_height: 480,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                read_mode_base: 0x0000,
            },
            Self::Binned376x240 => ModeInfo {
                output_width: 376,
                output_height: 240,
                col_start: ARRAY_COL_START,
                row_start: ARRAY_ROW_START,
                window_width: 752,
                window_height: 480,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                read_mode_base: reg::READ_MODE_BIN2X2,
            },
            Self::Binned188x120 => ModeInfo {
                output_width: 188,
                output_height: 120,
                col_start: ARRAY_COL_START,
                row_start: ARRAY_ROW_START,
                window_width: 752,
                window_height: 480,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                read_mode_base: reg::READ_MODE_BIN4X4,
            },
        }
    }

    /// Returns the mode's metadata at the nominal `26.6 MHz` pixel clock.
    pub const fn info(self) -> ModeInfo {
        self.info_with_clock(PIXEL_RATE_26_6MHZ_HZ)
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels after binning.
    pub output_width: u16,
    /// Active output height in lines after binning.
    pub output_height: u16,
    /// `COLUMN_START_A` (`0x01`) register value.
    pub col_start: u16,
    /// `ROW_START_A` (`0x02`) register value.
    pub row_start: u16,
    /// `WINDOW_WIDTH_A` (`0x04`) register value.
    pub window_width: u16,
    /// `WINDOW_HEIGHT_A` (`0x03`) register value.
    pub window_height: u16,
    /// `HORIZONTAL_BLANKING_A` (`0x05`) register value.
    pub hblank: u16,
    /// Default `VERTICAL_BLANKING_A` (`0x06`) register value.
    pub default_vblank: u16,
    /// Minimum safe `VERTICAL_BLANKING_A` value.
    pub min_vblank: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// Base `READ_MODE_A` (`0x0D`) binning bits without flip flags.
    pub read_mode_base: u16,
}

impl ModeInfo {
    /// Effective horizontal line length (`output_width + hblank`) in pixel clocks.
    pub const fn hts(self) -> u16 {
        self.output_width.saturating_add(self.hblank)
    }

    /// Vertical total size (`output_height + vblank`) for `vblank`.
    pub const fn vts_for_vblank(self, vblank: u16) -> u16 {
        self.output_height.saturating_add(vblank)
    }

    /// Default vertical total size (`output_height + default_vblank`).
    pub const fn default_vts(self) -> u16 {
        self.vts_for_vblank(self.default_vblank)
    }

    /// Minimum vertical total size (`output_height + min_vblank`).
    pub const fn min_vts(self) -> u16 {
        self.vts_for_vblank(self.min_vblank)
    }

    /// Maximum vertical total size (`output_height + MAX_VBLANK`).
    pub const fn max_vts(self) -> u16 {
        self.vts_for_vblank(MAX_VBLANK)
    }

    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, EXPOSURE_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        let hts = self.hts();
        if hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
        let denom = (hts as u64) * 1_000_000u64;
        let lines = div_u64_by_u16(div_u64_by_1_000_000(num.saturating_add(denom / 2)), hts);
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > EXPOSURE_MAX as u64 {
            EXPOSURE_MAX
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
        let num = (lines as u64) * (self.hts() as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_26_6MHZ_HZ {
            // 26_600_000 = 64 * 3_125 * 133
            div_u64_by_u16(div_u64_by_u16(rounded >> 6, 3_125), 133)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            // 24_000_000 = 256 * 15_625 * 6
            div_u64_by_u16(div_u64_by_u16(rounded >> 8, 15_625), 6)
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

    /// Returns `(min_vts, max_vts)` valid for this mode (`min_vblank..=MAX_VBLANK`).
    pub const fn vts_limits(self) -> (u16, u16) {
        (self.min_vts(), self.max_vts())
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to [`Self::vts_limits`] (zero floats, zero `__udivdi3`).
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let (min_vts, max_vts) = self.vts_limits();
        let hts = self.hts();
        if hts == 0 || self.pixel_rate_hz == 0 {
            return min_vts;
        }
        let num = (target_period_us as u64) * (self.pixel_rate_hz as u64);
        let denom = (hts as u64) * 1_000_000u64;
        let lines = div_u64_by_u16(div_u64_by_1_000_000(num.saturating_add(denom / 2)), hts);
        if lines < min_vts as u64 {
            min_vts
        } else if lines > max_vts as u64 {
            max_vts
        } else {
            lines as u16
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `EXPOSURE_MAX`.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=min(vts - 2, EXPOSURE_MAX)` and
    /// never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_capped = if hw_sub > EXPOSURE_MAX {
            EXPOSURE_MAX
        } else {
            hw_sub
        };
        let hw_max = if hw_capped < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            hw_capped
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

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us`,
    /// the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `599` = `59.9 fps`) for `vblank`.
    pub const fn frame_rate_hz_x10(self, vblank: u16) -> u32 {
        let hts = self.hts();
        let vts = self.vts_for_vblank(vblank);
        let denom = (hts as u64) * (vts as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(div_u64_by_u16(num.saturating_add(denom / 2), hts), vts);
        if hz_x10 > u32::MAX as u64 {
            u32::MAX
        } else {
            hz_x10 as u32
        }
    }

    /// Maximum achievable frame rate in tenths of a hertz at [`min_vblank`](Self::min_vblank).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vblank)
    }

    /// Computes `VERTICAL_BLANKING_A` for target `fps_x10` (`Hz * 10`), clamped to
    /// `[min_vblank, MAX_VBLANK]`.
    pub const fn vblank_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
        let hts = self.hts();
        if fps_x10 == 0 || hts == 0 {
            return None;
        }
        let denom = (hts as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), hts);
        let vts = if fps_x10 <= u16::MAX as u32 {
            div_u64_by_u16(step1, fps_x10 as u16)
        } else {
            div_u64_fallback(step1, fps_x10 as u64)
        };
        let min_vts = self.min_vts() as u64;
        let max_vts = self.max_vts() as u64;
        let clamped_vts = if vts < min_vts {
            min_vts
        } else if vts > max_vts {
            max_vts
        } else {
            vts
        };
        Some((clamped_vts as u16).saturating_sub(self.output_height))
    }
}

const _: () = {
    let wvga = Mode::Wvga752x480.info();
    assert!(wvga.frame_period_us(wvga.default_vts()) == 16_697);
    assert!(wvga.budget_capped_exposure_lines(wvga.default_vts(), u32::MAX, 0) == 523);
    assert!(wvga.max_exposure_us(wvga.default_vts(), 0) == 16_634);
    assert!(wvga.max_exposure_us(wvga.default_vts(), 1_500) <= 15_197);
    assert!(
        wvga.budget_capped_exposure_lines(wvga.default_vts(), 10_000, u32::MAX) == EXPOSURE_MIN
    );

    let vga = Mode::Vga640x480.info();
    assert!(vga.frame_period_us(vga.default_vts()) == 14_487);

    let bin2 = Mode::Binned376x240.info();
    assert!(bin2.frame_period_us(bin2.default_vts()) == 5_036);

    let bin4 = Mode::Binned188x120.info();
    assert!(bin4.frame_period_us(bin4.default_vts()) == 1_749);

    let wvga24 = Mode::Wvga752x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
    assert!(wvga24.frame_period_us(wvga24.default_vts()) == 18_506);
    assert!(wvga24.max_exposure_us(wvga24.default_vts(), 0) == 18_436);
};

/// Static sensor hardware configuration for [`Mt9v034::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x48`, `0x4C`, `0x58`, or `0x5C`).
    pub address: u8,
    /// Master / pixel clock rate in Hz (default `26_600_000`).
    pub pixel_rate_hz: u32,
    /// Enable Context A high-dynamic-range (`HDR`) knee points.
    pub hdr: bool,
    /// Initial horizontal mirror (`READ_MODE_A` bit 5).
    pub hflip: bool,
    /// Initial vertical flip (`READ_MODE_A` bit 4).
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            pixel_rate_hz: PIXEL_RATE_26_6MHZ_HZ,
            hdr: false,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and nominal `26.6 MHz` pixel clock.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            pixel_rate_hz: PIXEL_RATE_26_6MHZ_HZ,
            hdr: false,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets the external pixel clock rate in Hz.
    pub const fn with_pixel_rate_hz(mut self, pixel_rate_hz: u32) -> Self {
        self.pixel_rate_hz = pixel_rate_hz;
        self
    }

    /// Enables or disables Context A HDR mode.
    pub const fn with_hdr(mut self, hdr: bool) -> Self {
        self.hdr = hdr;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 gain multiplier (`256` = `1.0x`, `512` = `2.0x`, `1024` = `4.0x`) into an
/// MT9V034 `ANALOG_GAIN_A` (`0x35`) register code (`16..=64`, linear `code / 16`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u16 {
    let rounded = (gain_q8 as u32 + 8) >> 4;
    if rounded < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if rounded > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        rounded as u16
    }
}

/// Converts an MT9V034 `ANALOG_GAIN_A` (`0x35`) code (`16..=64`) back into a Q8.8 multiplier.
pub const fn gain_code_to_q8(code: u16) -> u16 {
    let clamped = if code < AGAIN_MIN {
        AGAIN_MIN
    } else if code > AGAIN_MAX {
        AGAIN_MAX
    } else {
        code
    };
    clamped << 4
}

/// Generic onsemi / Aptina MT9V034 global-shutter parallel CMOS camera driver.
#[derive(Debug)]
pub struct Mt9v034<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    vblank: u16,
    exposure_lines: u16,
    gain_code: u16,
    aec_enabled: bool,
    agc_enabled: bool,
    hdr: bool,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    trigger_mode: TriggerMode,
    test_pattern: TestPattern,
}

impl<I> Mt9v034<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or
    /// `config.pixel_rate_hz == 0`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) || config.pixel_rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Wvga752x480.info_with_clock(config.pixel_rate_hz);
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            vblank: mode.default_vblank,
            exposure_lines: mode.output_height,
            gain_code: AGAIN_MIN,
            aec_enabled: false,
            agc_enabled: false,
            hdr: config.hdr,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            trigger_mode: TriggerMode::Master,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x48`, `26.6 MHz` pixel clock).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Wvga752x480.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                pixel_rate_hz: PIXEL_RATE_26_6MHZ_HZ,
                hdr: false,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            vblank: mode.default_vblank,
            exposure_lines: mode.output_height,
            gain_code: AGAIN_MIN,
            aec_enabled: false,
            agc_enabled: false,
            hdr: false,
            hflip: false,
            vflip: false,
            streaming: false,
            trigger_mode: TriggerMode::Master,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current `VERTICAL_BLANKING_A` in lines.
    pub const fn vblank(&self) -> u16 {
        self.vblank
    }

    /// Returns the current vertical total size (`output_height + vblank`).
    pub const fn vts(&self) -> u16 {
        self.mode.vts_for_vblank(self.vblank)
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts())
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts(), vblank_guard_us)
    }

    /// Returns the current `TOTAL_SHUTTER_WIDTH_A` in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `ANALOG_GAIN_A` (`0x35`) register code (`16..=64`).
    pub const fn gain_code(&self) -> u16 {
        self.gain_code
    }

    /// Returns whether parallel pixel output streaming is enabled.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active [`TriggerMode`].
    pub const fn trigger_mode(&self) -> TriggerMode {
        self.trigger_mode
    }

    /// Returns whether Context A HDR mode is enabled.
    pub const fn is_hdr_enabled(&self) -> bool {
        self.hdr
    }

    /// Returns `(aec_enabled, agc_enabled)` for Context A.
    pub const fn auto_exposure_gain(&self) -> (bool, bool) {
        (self.aec_enabled, self.agc_enabled)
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

    const fn chip_control_word(&self) -> u16 {
        let mode_bits = match self.trigger_mode {
            TriggerMode::Master => reg::CHIP_CTRL_MASTER,
            TriggerMode::Snapshot => reg::CHIP_CTRL_SNAPSHOT,
        };
        let out_bit = if self.streaming {
            reg::CHIP_CTRL_PARALLEL_OUT
        } else {
            0
        };
        reg::CHIP_CTRL_SIMULTANEOUS | out_bit | mode_bits
    }

    const fn read_mode_word(&self) -> u16 {
        let mut val = self.mode.read_mode_base;
        if self.hflip {
            val |= reg::READ_MODE_HFLIP;
        }
        if self.vflip {
            val |= reg::READ_MODE_VFLIP;
        }
        val
    }

    const fn aec_agc_word(&self) -> u16 {
        let mut val = 0u16;
        if self.aec_enabled {
            val |= reg::AEC_ENABLE_A;
        }
        if self.agc_enabled {
            val |= reg::AGC_ENABLE_A;
        }
        val
    }
}

impl<I> SensorTimingInfo for Mt9v034<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        SensorClockProfile {
            xclk_hz: self.mode.pixel_rate_hz,
            pll_mult: 1,
            pll_prediv: 1,
            pll_sysdiv: 1,
            hts: self.mode.hts(),
            vts: self.vts(),
            active_height: self.mode.output_height,
            bpp: 10,
            lanes: 1,
        }
    }
}

impl<I: I2c> Mt9v034<I> {
    /// Reads the 16-bit `CHIP_VERSION` register (`0x00`).
    pub fn chip_id(&mut self) -> Result<u16> {
        self.read_u16(reg::CHIP_VERSION)
    }

    /// Verifies [`CHIP_ID`] (`0x1324`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Asserts software reset (`RESET = 0x0003`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_u16(reg::RESET, reg::RESET_SOFT | reg::RESET_AEC_AGC)?;
        self.configured = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures Context A window, blanking, binning, flips, HDR, manual
    /// exposure/gain, and leaves parallel output in standby (`streaming = false`).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.vblank = info.default_vblank;
        self.exposure_lines = info.output_height.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.gain_code = AGAIN_MIN;
        self.aec_enabled = false;
        self.agc_enabled = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        self.test_pattern = TestPattern::Disabled;

        self.write_u16(reg::REG_LOCK, reg::REG_UNLOCK_WORD)?;
        self.write_u16(reg::CHIP_CONTROL, self.chip_control_word())?;
        self.write_u16(reg::COLUMN_START_A, info.col_start)?;
        self.write_u16(reg::ROW_START_A, info.row_start)?;
        self.write_u16(reg::WINDOW_HEIGHT_A, info.window_height)?;
        self.write_u16(reg::WINDOW_WIDTH_A, info.window_width)?;
        self.write_u16(reg::HORIZONTAL_BLANKING_A, info.hblank)?;
        self.write_u16(reg::VERTICAL_BLANKING_A, self.vblank)?;
        self.write_u16(reg::READ_MODE_A, self.read_mode_word())?;
        self.write_u16(
            reg::SENSOR_TYPE_HDR,
            if self.hdr { reg::HDR_ENABLE_A } else { 0 },
        )?;
        self.write_u16(reg::AEC_AGC_ENABLE, self.aec_agc_word())?;
        self.write_u16(reg::TOTAL_SHUTTER_WIDTH_A, self.exposure_lines)?;
        self.write_u16(reg::ANALOG_GAIN_A, self.gain_code)?;
        self.write_u16(reg::TEST_PATTERN, 0x0000)?;
        self.write_u16(reg::RESERVED_CORE_20, 0x03D5)?;
        self.configured = true;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied register table verbatim, applies `mode`
    /// metadata & flips, and leaves parallel output in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal16],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.write_u16(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vblank = mode.default_vblank.clamp(mode.min_vblank, MAX_VBLANK);
        self.exposure_lines = mode.output_height.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.gain_code = AGAIN_MIN;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        self.write_u16(reg::READ_MODE_A, self.read_mode_word())?;
        self.write_u16(reg::CHIP_CONTROL, self.chip_control_word())?;
        self.configured = true;
        Ok(())
    }

    /// Enables parallel pixel output streaming (`CHIP_CONTROL |= PARALLEL_OUT`).
    pub fn stream_on(&mut self) -> Result<()> {
        let word = self.chip_control_word() | reg::CHIP_CTRL_PARALLEL_OUT;
        self.write_u16(reg::CHIP_CONTROL, word)?;
        self.streaming = true;
        Ok(())
    }

    /// Disables parallel pixel output (`CHIP_CONTROL &= !PARALLEL_OUT`).
    pub fn stream_off(&mut self) -> Result<()> {
        let word = self.chip_control_word() & !reg::CHIP_CTRL_PARALLEL_OUT;
        self.write_u16(reg::CHIP_CONTROL, word)?;
        self.streaming = false;
        Ok(())
    }

    /// Selects master free-run vs external hardware snapshot trigger mode (`CHIP_CONTROL`).
    pub fn set_trigger_mode(&mut self, mode: TriggerMode) -> Result<()> {
        let prev = self.trigger_mode;
        self.trigger_mode = mode;
        let res = self.write_u16(reg::CHIP_CONTROL, self.chip_control_word());
        if res.is_err() {
            self.trigger_mode = prev;
        }
        res
    }

    /// Sets vertical blanking (`VERTICAL_BLANKING_A`, `0x06`), clamped to `[mode.min_vblank, MAX_VBLANK]`.
    pub fn set_vblank(&mut self, vblank: u16) -> Result<u16> {
        let clamped = vblank.clamp(self.mode.min_vblank, MAX_VBLANK);
        self.write_u16(reg::VERTICAL_BLANKING_A, clamped)?;
        self.vblank = clamped;
        Ok(clamped)
    }

    /// Adjusts vertical blanking for target `fps_x10` (`Hz * 10`, e.g. `600` = `60.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vblank = self
            .mode
            .vblank_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vblank(target_vblank)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets `TOTAL_SHUTTER_WIDTH_A` (`0x0B`) in whole lines, clamped to `[EXPOSURE_MIN, EXPOSURE_MAX]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = lines.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.write_u16(reg::TOTAL_SHUTTER_WIDTH_A, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    /// Returns written lines.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .mode
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Sets raw `ANALOG_GAIN_A` (`0x35`) register code, clamped to `[AGAIN_MIN, AGAIN_MAX]`.
    pub fn set_gain_code(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16(reg::ANALOG_GAIN_A, clamped)?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`, `1024` = `4.0x`), returning the
    /// register code written (`16..=64`).
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code(gain_q8_to_code(gain_q8))
    }

    /// Enables or disables on-chip automatic exposure (`AEC`) and automatic gain (`AGC`).
    pub fn set_auto_exposure_gain(&mut self, aec: bool, agc: bool) -> Result<()> {
        let prev = (self.aec_enabled, self.agc_enabled);
        self.aec_enabled = aec;
        self.agc_enabled = agc;
        let res = self.write_u16(reg::AEC_AGC_ENABLE, self.aec_agc_word());
        if res.is_err() {
            self.aec_enabled = prev.0;
            self.agc_enabled = prev.1;
        }
        res
    }

    /// Enables or disables Context A HDR mode (`SENSOR_TYPE_HDR`, `0x0F`).
    pub fn set_hdr(&mut self, enabled: bool) -> Result<()> {
        let word = if enabled { reg::HDR_ENABLE_A } else { 0 };
        self.write_u16(reg::SENSOR_TYPE_HDR, word)?;
        self.hdr = enabled;
        Ok(())
    }

    /// Configures the `LED_OUT` illumination strobe pin (`LED_OUT_CONTROL`, `0x1B`).
    pub fn set_led_strobe(&mut self, enabled: bool, invert: bool) -> Result<()> {
        let mut word = 0u16;
        if !enabled {
            word |= reg::LED_OUT_DISABLE;
        }
        if invert {
            word |= reg::LED_OUT_INVERT;
        }
        self.write_u16(reg::LED_OUT_CONTROL, word)
    }

    /// Sets horizontal mirror (`READ_MODE_A` bit 5).
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_u16(reg::READ_MODE_A, self.read_mode_word());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Sets vertical flip (`READ_MODE_A` bit 4).
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_u16(reg::READ_MODE_A, self.read_mode_word());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in digital test pattern (`TEST_PATTERN`, `0x7F`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16(reg::TEST_PATTERN, pattern.encode())?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 16-bit big-endian register value at 8-bit `register`.
    pub fn read_u16(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Writes one 16-bit big-endian register value at 8-bit `register`.
    pub fn write_u16(&mut self, register: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[register, hi, lo])
            .map_err(i2c_status)
    }
}

impl<I: I2c> CameraControl for Mt9v034<I> {
    fn stream_on(&mut self) -> Result<()> {
        Mt9v034::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Mt9v034::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Mt9v034::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Mt9v034::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Mt9v034::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Mt9v034::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Mt9v034::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Mt9v034<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Mt9v034::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Mt9v034::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Mt9v034::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Mt9v034<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Mt9v034::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_vblank = self.set_vblank(clamped.saturating_sub(self.mode.output_height))?;
        Ok(self.mode.vts_for_vblank(applied_vblank))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Mt9v034<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::CHIP_VERSION).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.chip_id_async().await?;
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
        self.write_u16_async(reg::RESET, reg::RESET_SOFT | reg::RESET_AEC_AGC)
            .await?;
        self.configured = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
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
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.vblank = info.default_vblank;
        self.exposure_lines = info.output_height.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.gain_code = AGAIN_MIN;
        self.aec_enabled = false;
        self.agc_enabled = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        self.test_pattern = TestPattern::Disabled;

        self.write_u16_async(reg::REG_LOCK, reg::REG_UNLOCK_WORD)
            .await?;
        self.write_u16_async(reg::CHIP_CONTROL, self.chip_control_word())
            .await?;
        self.write_u16_async(reg::COLUMN_START_A, info.col_start)
            .await?;
        self.write_u16_async(reg::ROW_START_A, info.row_start)
            .await?;
        self.write_u16_async(reg::WINDOW_HEIGHT_A, info.window_height)
            .await?;
        self.write_u16_async(reg::WINDOW_WIDTH_A, info.window_width)
            .await?;
        self.write_u16_async(reg::HORIZONTAL_BLANKING_A, info.hblank)
            .await?;
        self.write_u16_async(reg::VERTICAL_BLANKING_A, self.vblank)
            .await?;
        self.write_u16_async(reg::READ_MODE_A, self.read_mode_word())
            .await?;
        self.write_u16_async(
            reg::SENSOR_TYPE_HDR,
            if self.hdr { reg::HDR_ENABLE_A } else { 0 },
        )
        .await?;
        self.write_u16_async(reg::AEC_AGC_ENABLE, self.aec_agc_word())
            .await?;
        self.write_u16_async(reg::TOTAL_SHUTTER_WIDTH_A, self.exposure_lines)
            .await?;
        self.write_u16_async(reg::ANALOG_GAIN_A, self.gain_code)
            .await?;
        self.write_u16_async(reg::TEST_PATTERN, 0x0000).await?;
        self.write_u16_async(reg::RESERVED_CORE_20, 0x03D5).await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`init_with_table`](Self::init_with_table).
    pub async fn init_with_table_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[RegVal16],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        for entry in table {
            self.write_u16_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vblank = mode.default_vblank.clamp(mode.min_vblank, MAX_VBLANK);
        self.exposure_lines = mode.output_height.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.gain_code = AGAIN_MIN;
        self.streaming = false;
        self.trigger_mode = TriggerMode::Master;
        self.write_u16_async(reg::READ_MODE_A, self.read_mode_word())
            .await?;
        self.write_u16_async(reg::CHIP_CONTROL, self.chip_control_word())
            .await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        let word = self.chip_control_word() | reg::CHIP_CTRL_PARALLEL_OUT;
        self.write_u16_async(reg::CHIP_CONTROL, word).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        let word = self.chip_control_word() & !reg::CHIP_CTRL_PARALLEL_OUT;
        self.write_u16_async(reg::CHIP_CONTROL, word).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_trigger_mode`](Self::set_trigger_mode).
    pub async fn set_trigger_mode_async(&mut self, mode: TriggerMode) -> Result<()> {
        let prev = self.trigger_mode;
        self.trigger_mode = mode;
        let res = self
            .write_u16_async(reg::CHIP_CONTROL, self.chip_control_word())
            .await;
        if res.is_err() {
            self.trigger_mode = prev;
        }
        res
    }

    /// Async twin of [`set_vblank`](Self::set_vblank).
    pub async fn set_vblank_async(&mut self, vblank: u16) -> Result<u16> {
        let clamped = vblank.clamp(self.mode.min_vblank, MAX_VBLANK);
        self.write_u16_async(reg::VERTICAL_BLANKING_A, clamped)
            .await?;
        self.vblank = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vblank = self
            .mode
            .vblank_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vblank_async(target_vblank).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = lines.clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.write_u16_async(reg::TOTAL_SHUTTER_WIDTH_A, clamped)
            .await?;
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
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_code`](Self::set_gain_code).
    pub async fn set_gain_code_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16_async(reg::ANALOG_GAIN_A, clamped).await?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code_async(gain_q8_to_code(gain_q8)).await
    }

    /// Async twin of [`set_auto_exposure_gain`](Self::set_auto_exposure_gain).
    pub async fn set_auto_exposure_gain_async(&mut self, aec: bool, agc: bool) -> Result<()> {
        let prev = (self.aec_enabled, self.agc_enabled);
        self.aec_enabled = aec;
        self.agc_enabled = agc;
        let res = self
            .write_u16_async(reg::AEC_AGC_ENABLE, self.aec_agc_word())
            .await;
        if res.is_err() {
            self.aec_enabled = prev.0;
            self.agc_enabled = prev.1;
        }
        res
    }

    /// Async twin of [`set_hdr`](Self::set_hdr).
    pub async fn set_hdr_async(&mut self, enabled: bool) -> Result<()> {
        let word = if enabled { reg::HDR_ENABLE_A } else { 0 };
        self.write_u16_async(reg::SENSOR_TYPE_HDR, word).await?;
        self.hdr = enabled;
        Ok(())
    }

    /// Async twin of [`set_led_strobe`](Self::set_led_strobe).
    pub async fn set_led_strobe_async(&mut self, enabled: bool, invert: bool) -> Result<()> {
        let mut word = 0u16;
        if !enabled {
            word |= reg::LED_OUT_DISABLE;
        }
        if invert {
            word |= reg::LED_OUT_INVERT;
        }
        self.write_u16_async(reg::LED_OUT_CONTROL, word).await
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_u16_async(reg::READ_MODE_A, self.read_mode_word())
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
        let res = self
            .write_u16_async(reg::READ_MODE_A, self.read_mode_word())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16_async(reg::TEST_PATTERN, pattern.encode())
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_u16`](Self::read_u16).
    pub async fn read_u16_async(&mut self, register: u8) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Async twin of [`write_u16`](Self::write_u16).
    pub async fn write_u16_async(&mut self, register: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[register, hi, lo])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Mt9v034<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Mt9v034::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Mt9v034::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Mt9v034::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Mt9v034::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Mt9v034::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Mt9v034::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Mt9v034::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Mt9v034<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Mt9v034::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Mt9v034::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Mt9v034::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Mt9v034<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Mt9v034::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_vblank = self
            .set_vblank_async(clamped.saturating_sub(self.mode.output_height))
            .await?;
        Ok(self.mode.vts_for_vblank(applied_vblank))
    }
}

/// Exact 64-by-16 unsigned division using only 32-bit `u32` divides (avoids `__udivdi3` on RV32).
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
    fn mode_fps_exposure_and_linear_gain_are_exact_integer() {
        let wvga = Mode::Wvga752x480.info();
        assert_eq!(wvga.hts(), 846);
        assert_eq!(wvga.default_vts(), 525);
        // 26_600_000 / (846 * 525) = 59.889... -> 599 (59.9 fps)
        assert_eq!(wvga.frame_rate_hz_x10(wvga.default_vblank), 599);
        // Max at min_vblank = 4 (vts = 484): 26_600_000 / (846 * 484) = 64.96 -> 650 (65.0 fps)
        assert_eq!(wvga.max_fps_x10(), 650);
        // Target 30.0 fps -> vts = round(26_600_000 / (846 * 30)) = 1048 -> vblank = 568
        assert_eq!(wvga.vblank_for_fps_x10(300), Some(568));
        assert_eq!(wvga.frame_rate_hz_x10(568), 300);
        assert_eq!(wvga.vblank_for_fps_x10(0), None);

        // Exposure: 100 lines @ 846 / 26.6 MHz = 3180.45 us -> 3180 us
        assert_eq!(wvga.lines_to_exposure_us(100), 3_180);
        assert_eq!(wvga.exposure_us_to_lines(3_180), 100);

        // 24 MHz clock exact path: 100 lines @ 846 / 24 MHz = 3525 us
        let wvga_24 = Mode::Wvga752x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
        assert_eq!(wvga_24.lines_to_exposure_us(100), 3_525);
        assert_eq!(wvga_24.exposure_us_to_lines(3_525), 100);

        // 2x2 binned: 376x240, hts = 470, default vts = 285 -> 198.6 fps (1986)
        let bin2 = Mode::Binned376x240.info();
        assert_eq!(bin2.frame_rate_hz_x10(bin2.default_vblank), 1_986);

        // Linear 16..=64 gain round-trip
        assert_eq!(gain_q8_to_code(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_code(256), 16);
        assert_eq!(gain_q8_to_code(384), 24);
        assert_eq!(gain_q8_to_code(512), 32);
        assert_eq!(gain_q8_to_code(1_024), 64);
        assert_eq!(gain_q8_to_code(u16::MAX), AGAIN_MAX);
        assert_eq!(gain_code_to_q8(16), 256);
        assert_eq!(gain_code_to_q8(32), 512);
        assert_eq!(gain_code_to_q8(64), 1_024);

        // Test pattern encodings
        assert_eq!(TestPattern::Disabled.encode(), 0x0000);
        assert_eq!(TestPattern::Constant(0x02AA).encode(), 0x22AA);
        assert_eq!(TestPattern::VerticalShade.encode(), 0x2800);
        assert_eq!(TestPattern::HorizontalShade.encode(), 0x3000);
        assert_eq!(TestPattern::DiagonalShade.encode(), 0x3800);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes_and_clocks() {
        for mode in [
            Mode::Wvga752x480,
            Mode::Vga640x480,
            Mode::Binned376x240,
            Mode::Binned188x120,
        ] {
            for clock in [PIXEL_RATE_26_6MHZ_HZ, PIXEL_RATE_24MHZ_HZ] {
                let info = mode.info_with_clock(clock);
                let vts = info.default_vts();
                let period_us = info.frame_period_us(vts);
                assert!(period_us >= 1_500);

                let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
                assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
                assert_eq!(
                    info.max_exposure_us(vts, 0),
                    info.lines_to_exposure_us(lines_0)
                );

                let guard_us = 500;
                let lines_guarded = info.budget_capped_exposure_lines(vts, 100_000, guard_us);
                let actual_us = info.lines_to_exposure_us(lines_guarded);
                assert!(actual_us <= period_us - guard_us);
                assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

                // Under-budget request passes through untouched.
                let small_lines = info.budget_capped_exposure_lines(vts, 600, guard_us);
                assert_eq!(small_lines, info.exposure_us_to_lines(600));

                // Guard larger than frame period clamps cleanly to EXPOSURE_MIN.
                assert_eq!(
                    info.budget_capped_exposure_lines(vts, 10_000, period_us + 100),
                    EXPOSURE_MIN
                );
                // Degenerate tiny VTS stays safe.
                assert_eq!(
                    info.budget_capped_exposure_lines(1, 10_000, 0),
                    EXPOSURE_MIN
                );
            }
        }
    }
}
