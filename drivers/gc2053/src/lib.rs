//! Generic, board-agnostic GalaxyCore GC2053 2 MP 1080p (`1920x1080`) 1-lane / 2-lane MIPI-CSI
//! low-light CMOS image sensor driver over I2C (`0x37` / `0x3F`, 8-bit register addresses with
//! `0xFE` bank page selection).
//!
//! Status: `untested on board`.
//!
//! Supports `1920x1080 @ 30.0 FPS` (`Fhd1920x1080Fps30`), `1280x720 @ 60.0 FPS` (`Hd1280x720Fps60`),
//! and `640x480 @ 60.0 FPS` (`Vga640x480Fps60`, up to `90.0 FPS`) presets across 1-lane and 2-lane
//! MIPI-CSI output (`0x3E`), 14-bit manual exposure (`0x03`/`0x04`), 14-bit frame-length (`VTS`)
//! frame-rate control (`0x41`/`0x42`), stepped datasheet analog gain (`0xB4`/`0xB8`) combined with
//! Q6 digital gain (`0xB1`/`0xB2`), horizontal mirror / vertical flip (`0x17`), Page 1 test pattern
//! generator (`0x8C`), and caller-supplied paged initialization tables via
//! [`Gc2053::init_with_table`]. All exposure, `VTS`, frame-rate, and analog/digital gain math uses
//! pure 32-bit integer arithmetic with zero floating-point codegen, zero `__udivdi3`, and zero
//! steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, 7-bit I2C addresses (`0x37` default, `0x3F` alternate via `SID`), chip ID
//! (`0xF0 = 0x20`, `0xF1 = 0x53`), page select / soft reset (`0xFE`), 14-bit exposure
//! (`0x03`/`0x04`), `HTS` (`0x05`/`0x06`), `VTS` (`0x41`/`0x42`), mirror/flip (`0x17`), MIPI
//! stream control (`0x3E`), crop window (`0x90..=0x98`), split analog/digital gain
//! (`0xB1`/`0xB2`/`0xB4`/`0xB8`/`0xB9`), and Page 1 test pattern (`0x8C`) are transcribed from the
//! GalaxyCore GC2053 Datasheet and open-source Linux V4L2 (`drivers/media/i2c/gc2053.c`) GC2053
//! drivers.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C slave address of the GC2053 (`0x37`; 8-bit `0x6E`/`0x6F`).
pub const DEFAULT_ADDRESS: u8 = 0x37;
/// Alternate 7-bit I2C slave address selected by the `SID` pin (`0x3F`; 8-bit `0x7E`/`0x7F`).
pub const ALT_ADDRESS: u8 = 0x3F;

/// Expected 16-bit chip ID (`0xF0 = 0x20`, `0xF1 = 0x53` on Page 0).
pub const CHIP_ID: u16 = 0x2053;

/// Full active pixel array width (`1920`).
pub const ARRAY_WIDTH: u16 = 1_920;
/// Full active pixel array height (`1080`).
pub const ARRAY_HEIGHT: u16 = 1_080;

/// Nominal 1080p30 / 720p60 pixel clock rate in Hz (`74.25 MHz` = `16 * 15_625 * 297`).
pub const PIXEL_RATE_DEFAULT_HZ: u32 = 74_250_000;

/// Maximum 14-bit vertical total size (`VTS`, `0x41`/`0x42`).
pub const VTS_MAX: u16 = 0x3FFF;
/// Minimum manual exposure in whole lines (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Maximum 14-bit manual exposure register value (`0x3FFF`).
pub const EXPOSURE_MAX: u16 = 0x3FFF;
/// Required margin between `VTS` and maximum manual exposure in lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Minimum Q6 digital gain (`1.0x` = `64 / 64`).
const MIN_DIG_GAIN_Q6: u32 = 64;
/// Maximum Q6 digital gain (`15.984x` = `1023 / 64`, `dig_gain_int = 15`, `dig_gain_frac = 0xFC`).
const MAX_DIG_GAIN_Q6: u32 = 1_023;

/// GC2053 datasheet stepped analog gain table: `(gain_q8, col_gain_reg)` indexed by
/// `ANA_GAIN_INDEX` (`0xB4`, `0..=16`).
///
/// Covers `1.0x` (`256`) through `15.2x` (`3891`) in logarithmic steps; fine precision between
/// analog steps and extended low-light gain above `15.2x` are supplied by the `0xB1`/`0xB2`
/// digital gain registers (`1.0x..=15.98x` in `1/64` steps).
pub const ANA_GAIN_TABLE: [(u16, u8); 17] = [
    (256, 0x01),   //  0:  1.0x
    (307, 0x01),   //  1:  1.2x
    (358, 0x01),   //  2:  1.4x
    (410, 0x01),   //  3:  1.6x
    (486, 0x01),   //  4:  1.9x
    (589, 0x02),   //  5:  2.3x
    (691, 0x02),   //  6:  2.7x
    (819, 0x03),   //  7:  3.2x
    (973, 0x03),   //  8:  3.8x
    (1_152, 0x04), //  9:  4.5x
    (1_382, 0x05), // 10:  5.4x
    (1_638, 0x06), // 11:  6.4x
    (1_946, 0x07), // 12:  7.6x
    (2_304, 0x09), // 13:  9.0x
    (2_765, 0x0A), // 14: 10.8x
    (3_277, 0x0C), // 15: 12.8x
    (3_891, 0x0F), // 16: 15.2x
];

/// Register bank page selected via register `0xFE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Page {
    /// Page 0: timing, crop window, exposure, analog/digital gain, flips, MIPI output, chip ID.
    #[default]
    P0 = 0x00,
    /// Page 1: ISP / test-pattern / dark-level registers.
    P1 = 0x01,
    /// Page 2: analog / column / bias registers.
    P2 = 0x02,
    /// Page 3: MIPI PHY / CSI-2 timing registers.
    P3 = 0x03,
}

/// GalaxyCore GC2053 8-bit register addresses (Page 0 unless prefixed with `P1_`).
pub mod reg {
    /// Manual 14-bit exposure high byte (`[5:0]` = `exp[13:8]`).
    pub const EXPOSURE_H: u8 = 0x03;
    /// Manual 14-bit exposure low byte (`exp[7:0]`).
    pub const EXPOSURE_L: u8 = 0x04;
    /// Horizontal total size (`HTS`) high byte (`[5:0]`).
    pub const HTS_H: u8 = 0x05;
    /// Horizontal total size (`HTS`) low byte.
    pub const HTS_L: u8 = 0x06;
    /// Horizontal mirror / vertical flip control (`0x80` base, `bit 0` HFLIP, `bit 1` VFLIP).
    pub const FLIP_MIRROR: u8 = 0x17;
    /// MIPI output / stream control (`0x91` 2-lane on, `0x81` 1-lane on, `0x00` standby).
    pub const STREAM_CTRL: u8 = 0x3E;
    /// Vertical total size (`VTS` frame length lines) high byte (`[5:0]`).
    pub const VTS_H: u8 = 0x41;
    /// Vertical total size (`VTS` frame length lines) low byte.
    pub const VTS_L: u8 = 0x42;
    /// Output window crop enable (`0x01` enable).
    pub const CROP_EN: u8 = 0x90;
    /// Crop window Y start high byte.
    pub const CROP_Y_START_H: u8 = 0x91;
    /// Crop window Y start low byte.
    pub const CROP_Y_START_L: u8 = 0x92;
    /// Crop window X start high byte.
    pub const CROP_X_START_H: u8 = 0x93;
    /// Crop window X start low byte.
    pub const CROP_X_START_L: u8 = 0x94;
    /// Crop output height high byte.
    pub const CROP_HEIGHT_H: u8 = 0x95;
    /// Crop output height low byte.
    pub const CROP_HEIGHT_L: u8 = 0x96;
    /// Crop output width high byte.
    pub const CROP_WIDTH_H: u8 = 0x97;
    /// Crop output width low byte.
    pub const CROP_WIDTH_L: u8 = 0x98;
    /// Digital / auto gain integer part (`[3:0]`, `0x01` = `1.0x`).
    pub const DIG_GAIN_INT: u8 = 0xB1;
    /// Digital / auto gain fractional part (`[7:2]` = `frac_64 << 2`, `1/64` steps).
    pub const DIG_GAIN_FRAC: u8 = 0xB2;
    /// Coarse analog gain step index (`0..=16`).
    pub const ANA_GAIN_INDEX: u8 = 0xB4;
    /// Column / pre-gain integer register paired with `ANA_GAIN_INDEX`.
    pub const COL_GAIN: u8 = 0xB8;
    /// Column / pre-gain fractional register (`0x00` when fine gain is driven by `0xB1`/`0xB2`).
    pub const COL_GAIN_FINE: u8 = 0xB9;
    /// Chip ID high byte (`0x20`, Page 0).
    pub const CHIP_ID_H: u8 = 0xF0;
    /// Chip ID low byte (`0x53`, Page 0).
    pub const CHIP_ID_L: u8 = 0xF1;
    /// Page select (`[1:0]`) and software reset (`bit 7 = 0x80`). Common across all pages.
    pub const PAGE_SELECT: u8 = 0xFE;

    /// Page 1: test pattern generator (`0x00` off, `0x11` color bars, `0x12` fade/walking bars).
    pub const P1_TEST_PATTERN: u8 = 0x8C;

    /// `PAGE_SELECT` software reset bit (`0x80`).
    pub const SOFT_RESET: u8 = 0x80;
    /// `FLIP_MIRROR` base value (`0x80`).
    pub const FLIP_BASE: u8 = 0x80;
    /// `FLIP_MIRROR` horizontal mirror bit (`bit 0`).
    pub const FLIP_HFLIP: u8 = 1 << 0;
    /// `FLIP_MIRROR` vertical flip bit (`bit 1`).
    pub const FLIP_VFLIP: u8 = 1 << 1;
    /// `STREAM_CTRL` standby / MIPI output off (`0x00`).
    pub const STREAM_OFF: u8 = 0x00;
    /// `STREAM_CTRL` 1-lane MIPI streaming on (`0x81`).
    pub const STREAM_ON_1LANE: u8 = 0x81;
    /// `STREAM_CTRL` 2-lane MIPI streaming on (`0x91`).
    pub const STREAM_ON_2LANE: u8 = 0x91;
    /// `CROP_EN` output window crop enable (`0x01`).
    pub const CROP_ENABLE: u8 = 0x01;
}

/// One paged 8-bit register / 8-bit value entry for caller-supplied initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// Register bank page (`0xFE`).
    pub page: Page,
    /// 8-bit register address within `page`.
    pub reg: u8,
    /// 8-bit register value.
    pub val: u8,
}

impl RegVal {
    /// Creates a Page 0 register-value entry.
    pub const fn p0(reg: u8, val: u8) -> Self {
        Self {
            page: Page::P0,
            reg,
            val,
        }
    }

    /// Creates a register-value entry on an explicit `page`.
    pub const fn new(page: Page, reg: u8, val: u8) -> Self {
        Self { page, reg, val }
    }
}

/// MIPI-CSI lane profile (`reg::STREAM_CTRL`, `0x3E`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneConfig {
    /// 1-lane MIPI-CSI output (`STREAM_CTRL = 0x81`).
    OneLane,
    /// 2-lane MIPI-CSI output (`STREAM_CTRL = 0x91`).
    #[default]
    TwoLane,
}

impl LaneConfig {
    /// Returns the Page 0 `STREAM_CTRL` (`0x3E`) byte that starts streaming for this lane profile.
    pub const fn stream_on_byte(self) -> u8 {
        match self {
            Self::OneLane => reg::STREAM_ON_1LANE,
            Self::TwoLane => reg::STREAM_ON_2LANE,
        }
    }
}

/// Built-in GC2053 Page 1 test pattern generator modes (`reg::P1_TEST_PATTERN`, `0x8C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout (`0x00`).
    #[default]
    Disabled,
    /// Standard color bars (`0x11`).
    ColorBars,
    /// Walking / fade color bars (`0x12`).
    FadeColorBars,
}

impl TestPattern {
    /// Returns the Page 1 `0x8C` register value for this pattern.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::ColorBars => 0x11,
            Self::FadeColorBars => 0x12,
        }
    }
}

/// Built-in GalaxyCore GC2053 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full HD `1920 x 1080` @ 30.0 FPS (`74.25 MHz`, `HTS = 2200`, `VTS = 1125`).
    #[default]
    Fhd1920x1080Fps30,
    /// HD `1280 x 720` @ 60.0 FPS (`74.25 MHz`, `HTS = 1650`, `VTS = 750`).
    Hd1280x720Fps60,
    /// Centered-crop VGA `640 x 480` @ 60.0 FPS (`74.25 MHz`, `HTS = 1650`, `VTS = 750`, up to
    /// `90.0 FPS` at `min_vts = 500`).
    Vga640x480Fps60,
}

impl Mode {
    /// Returns mode geometry and timing metadata at `pixel_rate_hz`.
    pub const fn info_with_clock(self, pixel_rate_hz: u32) -> ModeInfo {
        match self {
            Self::Fhd1920x1080Fps30 => ModeInfo {
                width: 1_920,
                height: 1_080,
                crop_x: 0,
                crop_y: 0,
                hts: 2_200,
                default_vts: 1_125,
                min_vts: 1_125,
                pixel_rate_hz,
            },
            Self::Hd1280x720Fps60 => ModeInfo {
                width: 1_280,
                height: 720,
                crop_x: 320,
                crop_y: 180,
                hts: 1_650,
                default_vts: 750,
                min_vts: 750,
                pixel_rate_hz,
            },
            Self::Vga640x480Fps60 => ModeInfo {
                width: 640,
                height: 480,
                crop_x: 640,
                crop_y: 300,
                hts: 1_650,
                default_vts: 750,
                min_vts: 500,
                pixel_rate_hz,
            },
        }
    }

    /// Returns mode metadata at the nominal `74.25 MHz` pixel clock.
    pub const fn info(self) -> ModeInfo {
        self.info_with_clock(PIXEL_RATE_DEFAULT_HZ)
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Horizontal crop window origin (`0x93`/`0x94`).
    pub crop_x: u16,
    /// Vertical crop window origin (`0x91`/`0x92`).
    pub crop_y: u16,
    /// Horizontal total line length (`HTS`, `0x05`/`0x06`) in pixel clocks.
    pub hts: u16,
    /// Default vertical total size (`VTS`, `0x41`/`0x42`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to
    /// `[EXPOSURE_MIN, EXPOSURE_MAX]`, using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_DEFAULT_HZ {
            // 74_250_000 / 1_000_000 == 297 / 4 exact.
            let num = (exposure_us as u64) * 297u64;
            let rounded = num.saturating_add((self.hts as u64) * 2);
            div_u64_by_u16(rounded >> 2, self.hts)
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_DEFAULT_HZ {
            // 1_000_000 / 74_250_000 == 4 / 297 exact.
            let num = (lines as u64) * (self.hts as u64) * 4u64;
            div_u64_by_u16(num.saturating_add(148), 297)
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

/// Split GalaxyCore GC2053 analog (`0xB4`/`0xB8`) and digital (`0xB1`/`0xB2`) gain registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GainRegs {
    /// Coarse analog gain step index (`0xB4`, `0..=16` into [`ANA_GAIN_TABLE`]).
    pub ana_coarse_idx: u8,
    /// Column / pre-gain integer register (`0xB8`) paired with `ana_coarse_idx`.
    pub col_gain: u8,
    /// Digital gain integer part (`0xB1` `[3:0]`, `1..=15`, `0x01` = `1.0x`).
    pub dig_gain_int: u8,
    /// Digital gain fractional part (`0xB2` `[7:2]` = `frac_64 << 2`, `1/64` steps).
    pub dig_gain_frac: u8,
}

impl GainRegs {
    /// Unity `1.0x` gain registers (`256` in Q8.8).
    pub const UNITY: Self = Self {
        ana_coarse_idx: 0,
        col_gain: 0x01,
        dig_gain_int: 0x01,
        dig_gain_frac: 0x00,
    };

    /// Clamps fields to valid GC2053 register bounds (`ana_coarse_idx <= 16`,
    /// `dig_gain_int` in `1..=15`, `dig_gain_frac` aligned to bits `[7:2]`).
    pub const fn normalize(self) -> Self {
        let max_idx = (ANA_GAIN_TABLE.len() - 1) as u8;
        let ana_coarse_idx = if self.ana_coarse_idx > max_idx {
            max_idx
        } else {
            self.ana_coarse_idx
        };
        let dig_gain_int = if self.dig_gain_int < 1 {
            1
        } else if self.dig_gain_int > 15 {
            15
        } else {
            self.dig_gain_int
        };
        Self {
            ana_coarse_idx,
            col_gain: self.col_gain,
            dig_gain_int,
            dig_gain_frac: self.dig_gain_frac & 0xFC,
        }
    }

    /// Computes effective combined gain in Q8.8 (`256` = `1.0x`) using pure 32-bit integer math.
    pub const fn to_gain_q8(self) -> u16 {
        let norm = self.normalize();
        let ana_q8 = ANA_GAIN_TABLE[norm.ana_coarse_idx as usize].0 as u32;
        let dig_q6 = ((norm.dig_gain_int as u32) << 6) | ((norm.dig_gain_frac as u32) >> 2);
        // total_q8 = ana_q8 * (dig_q6 / 64)
        let q8 = (ana_q8 * dig_q6 + 32) >> 6;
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

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into GC2053 stepped
/// analog (`1.0x..=15.2x`) plus Q6 digital (`1.0x..=15.98x`) gain registers using pure 32-bit
/// integer arithmetic (zero floats).
pub const fn gain_q8_to_regs(gain_q8: u16) -> GainRegs {
    if gain_q8 <= 256 {
        return GainRegs::UNITY;
    }
    let mut idx = 0usize;
    let mut i = 1usize;
    while i < ANA_GAIN_TABLE.len() {
        if ANA_GAIN_TABLE[i].0 <= gain_q8 {
            idx = i;
            i += 1;
        } else {
            break;
        }
    }
    let (ana_q8_u16, col_gain) = ANA_GAIN_TABLE[idx];
    let ana_q8 = ana_q8_u16 as u32;
    let target = gain_q8 as u32;
    let dig_q6_raw = ((target << 6) + (ana_q8 >> 1)) / ana_q8;
    let dig_q6 = if dig_q6_raw < MIN_DIG_GAIN_Q6 {
        MIN_DIG_GAIN_Q6
    } else if dig_q6_raw > MAX_DIG_GAIN_Q6 {
        MAX_DIG_GAIN_Q6
    } else {
        dig_q6_raw
    };
    GainRegs {
        ana_coarse_idx: idx as u8,
        col_gain,
        dig_gain_int: (dig_q6 >> 6) as u8,
        dig_gain_frac: ((dig_q6 & 0x3F) << 2) as u8,
    }
}

/// Static sensor hardware configuration for [`Gc2053::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x37` default, `0x3F` alternate).
    pub address: u8,
    /// MIPI-CSI lane count (`OneLane` or `TwoLane`).
    pub lanes: LaneConfig,
    /// Pixel clock rate in Hz (default `74_250_000`).
    pub pixel_rate_hz: u32,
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
            pixel_rate_hz: PIXEL_RATE_DEFAULT_HZ,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and 2-lane `74.25 MHz` defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: LaneConfig::TwoLane,
            pixel_rate_hz: PIXEL_RATE_DEFAULT_HZ,
            hflip: false,
            vflip: false,
        }
    }

    /// Selects 1-lane or 2-lane MIPI-CSI output.
    pub const fn with_lanes(mut self, lanes: LaneConfig) -> Self {
        self.lanes = lanes;
        self
    }

    /// Sets the pixel clock rate in Hz.
    pub const fn with_pixel_rate_hz(mut self, pixel_rate_hz: u32) -> Self {
        self.pixel_rate_hz = pixel_rate_hz;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic GalaxyCore GC2053 2 MP 1080p MIPI-CSI CMOS image sensor driver.
#[derive(Debug)]
pub struct Gc2053<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    active_page: Option<Page>,
    vts: u16,
    exposure_lines: u16,
    gains: GainRegs,
    hflip: bool,
    vflip: bool,
    test_pattern: TestPattern,
    streaming: bool,
}

impl<I> Gc2053<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or
    /// `config.pixel_rate_hz == 0`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) || config.pixel_rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Fhd1920x1080Fps30.info_with_clock(config.pixel_rate_hz);
        Ok(Self {
            bus,
            config,
            mode,
            active_page: None,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts.saturating_sub(EXPOSURE_MARGIN),
            gains: GainRegs::UNITY,
            hflip: config.hflip,
            vflip: config.vflip,
            test_pattern: TestPattern::Disabled,
            streaming: false,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x37`) with 2-lane `74.25 MHz` defaults.
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Fhd1920x1080Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                lanes: LaneConfig::TwoLane,
                pixel_rate_hz: PIXEL_RATE_DEFAULT_HZ,
                hflip: false,
                vflip: false,
            },
            mode,
            active_page: None,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gains: GainRegs::UNITY,
            hflip: false,
            vflip: false,
            test_pattern: TestPattern::Disabled,
            streaming: false,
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

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current vertical total lines (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current 14-bit manual exposure in whole lines.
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

    /// Returns the active [`TestPattern`].
    pub const fn test_pattern(&self) -> TestPattern {
        self.test_pattern
    }

    /// Returns whether MIPI-CSI streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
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
        let max = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn flip_mirror_byte(&self) -> u8 {
        let mut v = reg::FLIP_BASE;
        if self.hflip {
            v |= reg::FLIP_HFLIP;
        }
        if self.vflip {
            v |= reg::FLIP_VFLIP;
        }
        v
    }
}

impl<I: I2c> Gc2053<I> {
    /// Selects register bank `page` via `0xFE` when not already cached.
    pub fn select_page(&mut self, page: Page) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_raw(reg::PAGE_SELECT, page as u8)?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Reads the 16-bit chip ID (`0xF0`/`0xF1` on Page 0).
    pub fn chip_id(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        let hi = self.read_raw(reg::CHIP_ID_H)?;
        let lo = self.read_raw(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x2053`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues software reset (`0xFE = 0x80`), waits 10 ms, and resets cached page to `Page::P0`.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_raw(reg::PAGE_SELECT, reg::SOFT_RESET)?;
        self.active_page = None;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.select_page(Page::P0)?;
        Ok(())
    }

    /// Probes, soft-resets, programs `HTS`/`VTS`, crop window, flips, default exposure, unity
    /// gain, and disables test pattern while leaving MIPI output in standby (`streaming = false`).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        let vts = info.default_vts.clamp(info.min_vts, VTS_MAX);
        let exp = vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);

        self.write_p0(reg::STREAM_CTRL, reg::STREAM_OFF)?;
        self.write_p0_u14(reg::HTS_H, info.hts)?;
        self.write_p0_u14(reg::VTS_H, vts)?;
        self.write_p0(reg::CROP_EN, reg::CROP_ENABLE)?;
        self.write_p0_u14(reg::CROP_Y_START_H, info.crop_y)?;
        self.write_p0_u14(reg::CROP_X_START_H, info.crop_x)?;
        self.write_p0_u14(reg::CROP_HEIGHT_H, info.height)?;
        self.write_p0_u14(reg::CROP_WIDTH_H, info.width)?;
        self.write_p0(reg::FLIP_MIRROR, self.flip_mirror_byte())?;
        self.write_p0_u14(reg::EXPOSURE_H, exp)?;
        self.write_gains_raw(GainRegs::UNITY)?;

        self.select_page(Page::P1)?;
        self.write_raw(reg::P1_TEST_PATTERN, TestPattern::Disabled.reg_value())?;
        self.select_page(Page::P0)?;

        self.mode = info;
        self.vts = vts;
        self.exposure_lines = exp;
        self.gains = GainRegs::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied paged register table verbatim, applies
    /// flips, and leaves MIPI output in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.select_page(entry.page)?;
            self.write_raw(entry.reg, entry.val)?;
        }
        let vts = mode.default_vts.clamp(mode.min_vts, VTS_MAX);
        let exp = vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.write_p0(reg::FLIP_MIRROR, self.flip_mirror_byte())?;
        self.write_p0(reg::STREAM_CTRL, reg::STREAM_OFF)?;

        self.mode = mode;
        self.vts = vts;
        self.exposure_lines = exp;
        self.gains = GainRegs::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`STREAM_CTRL` = `0x91` for 2-lane or `0x81` for 1-lane).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_p0(reg::STREAM_CTRL, self.config.lanes.stream_on_byte())?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming into standby (`STREAM_CTRL = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_p0(reg::STREAM_CTRL, reg::STREAM_OFF)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`, `0x41`/`0x42`), clamped to `[mode.min_vts, VTS_MAX]`,
    /// re-clamping manual exposure if `VTS` shrinks.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_p0_u14(reg::VTS_H, clamped)?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_p0_u14(reg::EXPOSURE_H, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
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

    /// Sets 14-bit manual exposure in whole lines (`0x03`/`0x04`), clamped to
    /// `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_p0_u14(reg::EXPOSURE_H, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Writes explicit analog and digital gain registers (`0xB4`, `0xB8`, `0xB9`, `0xB1`, `0xB2`),
    /// returning the normalized values applied.
    pub fn set_gain_regs(&mut self, gains: GainRegs) -> Result<GainRegs> {
        let norm = gains.normalize();
        self.write_gains_raw(norm)?;
        self.gains = norm;
        Ok(norm)
    }

    /// Sets combined analog/digital gain from Q8.8 (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        let applied = self.set_gain_regs(regs)?;
        Ok(applied.to_gain_q8())
    }

    /// Enables or disables horizontal mirror (`FLIP_MIRROR` bit 0) with rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_p0(reg::FLIP_MIRROR, self.flip_mirror_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`FLIP_MIRROR` bit 1) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_p0(reg::FLIP_MIRROR, self.flip_mirror_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Selects the built-in Page 1 test pattern generator mode (`P1_TEST_PATTERN`, `0x8C`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.select_page(Page::P1)?;
        self.write_raw(reg::P1_TEST_PATTERN, pattern.reg_value())?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register on the currently selected page.
    pub fn read_raw(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to `register` on the currently selected page.
    pub fn write_raw(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_p0(&mut self, register: u8, value: u8) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(register, value)
    }

    fn write_p0_u14(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        self.select_page(Page::P0)?;
        let masked = value & 0x3FFF;
        self.write_raw(hi_reg, (masked >> 8) as u8)?;
        self.write_raw(hi_reg + 1, (masked & 0xFF) as u8)
    }

    fn write_gains_raw(&mut self, gains: GainRegs) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(reg::ANA_GAIN_INDEX, gains.ana_coarse_idx)?;
        self.write_raw(reg::COL_GAIN, gains.col_gain)?;
        self.write_raw(reg::COL_GAIN_FINE, 0x00)?;
        self.write_raw(reg::DIG_GAIN_INT, gains.dig_gain_int)?;
        self.write_raw(reg::DIG_GAIN_FRAC, gains.dig_gain_frac)
    }
}

impl<I: I2c> CameraControl for Gc2053<I> {
    fn stream_on(&mut self) -> Result<()> {
        Gc2053::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Gc2053::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Gc2053::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Gc2053::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Gc2053::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Gc2053::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Gc2053::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Gc2053<I> {
    /// Async twin of [`select_page`](Self::select_page).
    pub async fn select_page_async(&mut self, page: Page) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_raw_async(reg::PAGE_SELECT, page as u8).await?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        let hi = self.read_raw_async(reg::CHIP_ID_H).await?;
        let lo = self.read_raw_async(reg::CHIP_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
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
        self.write_raw_async(reg::PAGE_SELECT, reg::SOFT_RESET)
            .await?;
        self.active_page = None;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.select_page_async(Page::P0).await?;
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
        let vts = info.default_vts.clamp(info.min_vts, VTS_MAX);
        let exp = vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);

        self.write_p0_async(reg::STREAM_CTRL, reg::STREAM_OFF)
            .await?;
        self.write_p0_u14_async(reg::HTS_H, info.hts).await?;
        self.write_p0_u14_async(reg::VTS_H, vts).await?;
        self.write_p0_async(reg::CROP_EN, reg::CROP_ENABLE).await?;
        self.write_p0_u14_async(reg::CROP_Y_START_H, info.crop_y)
            .await?;
        self.write_p0_u14_async(reg::CROP_X_START_H, info.crop_x)
            .await?;
        self.write_p0_u14_async(reg::CROP_HEIGHT_H, info.height)
            .await?;
        self.write_p0_u14_async(reg::CROP_WIDTH_H, info.width)
            .await?;
        self.write_p0_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await?;
        self.write_p0_u14_async(reg::EXPOSURE_H, exp).await?;
        self.write_gains_raw_async(GainRegs::UNITY).await?;

        self.select_page_async(Page::P1).await?;
        self.write_raw_async(reg::P1_TEST_PATTERN, TestPattern::Disabled.reg_value())
            .await?;
        self.select_page_async(Page::P0).await?;

        self.mode = info;
        self.vts = vts;
        self.exposure_lines = exp;
        self.gains = GainRegs::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;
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
        for entry in table {
            self.select_page_async(entry.page).await?;
            self.write_raw_async(entry.reg, entry.val).await?;
        }
        let vts = mode.default_vts.clamp(mode.min_vts, VTS_MAX);
        let exp = vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        self.write_p0_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await?;
        self.write_p0_async(reg::STREAM_CTRL, reg::STREAM_OFF)
            .await?;

        self.mode = mode;
        self.vts = vts;
        self.exposure_lines = exp;
        self.gains = GainRegs::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_p0_async(reg::STREAM_CTRL, self.config.lanes.stream_on_byte())
            .await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_p0_async(reg::STREAM_CTRL, reg::STREAM_OFF)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_p0_u14_async(reg::VTS_H, clamped).await?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_p0_u14_async(reg::EXPOSURE_H, exp).await?;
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
        self.write_p0_u14_async(reg::EXPOSURE_H, clamped).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_regs`](Self::set_gain_regs).
    pub async fn set_gain_regs_async(&mut self, gains: GainRegs) -> Result<GainRegs> {
        let norm = gains.normalize();
        self.write_gains_raw_async(norm).await?;
        self.gains = norm;
        Ok(norm)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        let applied = self.set_gain_regs_async(regs).await?;
        Ok(applied.to_gain_q8())
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_p0_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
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
            .write_p0_async(reg::FLIP_MIRROR, self.flip_mirror_byte())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.select_page_async(Page::P1).await?;
        self.write_raw_async(reg::P1_TEST_PATTERN, pattern.reg_value())
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`write_raw`](Self::write_raw).
    pub async fn write_raw_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_p0_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(register, value).await
    }

    async fn write_p0_u14_async(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        let masked = value & 0x3FFF;
        self.write_raw_async(hi_reg, (masked >> 8) as u8).await?;
        self.write_raw_async(hi_reg + 1, (masked & 0xFF) as u8)
            .await
    }

    async fn write_gains_raw_async(&mut self, gains: GainRegs) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::ANA_GAIN_INDEX, gains.ana_coarse_idx)
            .await?;
        self.write_raw_async(reg::COL_GAIN, gains.col_gain).await?;
        self.write_raw_async(reg::COL_GAIN_FINE, 0x00).await?;
        self.write_raw_async(reg::DIG_GAIN_INT, gains.dig_gain_int)
            .await?;
        self.write_raw_async(reg::DIG_GAIN_FRAC, gains.dig_gain_frac)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Gc2053<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Gc2053::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Gc2053::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Gc2053::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Gc2053::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Gc2053::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Gc2053::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Gc2053::set_vflip_async(self, flip).await
    }
}

/// Exact 64-by-16 unsigned division using only 32-bit `u32` divides (zero `__udivdi3` on RV32).
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    if d == 0 {
        return 0;
    }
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

/// Binary restoring 64-bit unsigned division fallback for custom pixel rates or large divisors
/// (zero `__udivdi3`).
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
    fn mode_fps_and_exposure_math_are_exact_integer() {
        let fhd = Mode::Fhd1920x1080Fps30.info();
        assert_eq!(
            (fhd.width, fhd.height, fhd.crop_x, fhd.crop_y),
            (1_920, 1_080, 0, 0)
        );
        // 74_250_000 / (2200 * 1125) = 30.0 fps -> 300 exact
        assert_eq!(fhd.frame_rate_hz_x10(fhd.default_vts), 300);
        assert_eq!(fhd.max_fps_x10(), 300);
        // 15.0 fps -> vts = 2250 exact
        assert_eq!(fhd.vts_for_fps_x10(150), Some(2_250));
        assert_eq!(fhd.frame_rate_hz_x10(2_250), 150);
        assert_eq!(fhd.vts_for_fps_x10(0), None);
        // 675 lines @ 2200 / 74.25 MHz = 20_000 us exact
        assert_eq!(fhd.lines_to_exposure_us(675), 20_000);
        assert_eq!(fhd.exposure_us_to_lines(20_000), 675);

        let hd = Mode::Hd1280x720Fps60.info();
        assert_eq!(
            (hd.width, hd.height, hd.crop_x, hd.crop_y),
            (1_280, 720, 320, 180)
        );
        // 74_250_000 / (1650 * 750) = 60.0 fps -> 600 exact
        assert_eq!(hd.frame_rate_hz_x10(hd.default_vts), 600);
        assert_eq!(hd.max_fps_x10(), 600);
        assert_eq!(hd.vts_for_fps_x10(300), Some(1_500));
        // 450 lines @ 1650 / 74.25 MHz = 10_000 us exact
        assert_eq!(hd.lines_to_exposure_us(450), 10_000);
        assert_eq!(hd.exposure_us_to_lines(10_000), 450);

        let vga = Mode::Vga640x480Fps60.info();
        assert_eq!(
            (vga.width, vga.height, vga.crop_x, vga.crop_y),
            (640, 480, 640, 300)
        );
        assert_eq!(vga.frame_rate_hz_x10(vga.default_vts), 600);
        // 74_250_000 / (1650 * 500) = 90.0 fps -> 900 exact
        assert_eq!(vga.max_fps_x10(), 900);
        assert_eq!(vga.vts_for_fps_x10(900), Some(500));
        assert_eq!(vga.vts_for_fps_x10(1_200), Some(500));

        // Custom pixel rate fallback (half clock = 37.125 MHz).
        let half = Mode::Fhd1920x1080Fps30.info_with_clock(37_125_000);
        assert_eq!(half.frame_rate_hz_x10(half.default_vts), 150);
        assert_eq!(half.lines_to_exposure_us(675), 40_000);
        assert_eq!(half.exposure_us_to_lines(40_000), 675);
    }

    #[test]
    fn split_analog_and_digital_gain_math_is_monotonic_and_bounded() {
        assert_eq!(gain_q8_to_regs(0), GainRegs::UNITY);
        assert_eq!(gain_q8_to_regs(256), GainRegs::UNITY);
        assert_eq!(GainRegs::UNITY.to_gain_q8(), 256);

        // Exact table steps hit unity digital gain.
        let g4_5 = gain_q8_to_regs(1_152);
        assert_eq!(
            (
                g4_5.ana_coarse_idx,
                g4_5.col_gain,
                g4_5.dig_gain_int,
                g4_5.dig_gain_frac
            ),
            (9, 0x04, 1, 0)
        );
        assert_eq!(g4_5.to_gain_q8(), 1_152);

        let g9 = gain_q8_to_regs(2_304);
        assert_eq!(
            (
                g9.ana_coarse_idx,
                g9.col_gain,
                g9.dig_gain_int,
                g9.dig_gain_frac
            ),
            (13, 0x09, 1, 0)
        );
        assert_eq!(g9.to_gain_q8(), 2_304);

        // 2.0x (512) uses 1.9x analog (idx 4) + 1.047x digital (frac = 3 << 2 = 0x0C).
        let g2 = gain_q8_to_regs(512);
        assert_eq!(
            (
                g2.ana_coarse_idx,
                g2.col_gain,
                g2.dig_gain_int,
                g2.dig_gain_frac
            ),
            (4, 0x01, 1, 0x0C)
        );
        assert_eq!(g2.to_gain_q8(), 509);

        // Above 15.2x analog ceiling (3891) engages extended digital gain.
        let g32 = gain_q8_to_regs(8_192);
        assert_eq!(
            (
                g32.ana_coarse_idx,
                g32.col_gain,
                g32.dig_gain_int,
                g32.dig_gain_frac
            ),
            (16, 0x0F, 2, 0x1C)
        );
        assert_eq!(g32.to_gain_q8(), 8_208);

        // Saturation at maximum combined gain (~242.95x).
        let gmax = gain_q8_to_regs(u16::MAX);
        assert_eq!(
            (
                gmax.ana_coarse_idx,
                gmax.col_gain,
                gmax.dig_gain_int,
                gmax.dig_gain_frac
            ),
            (16, 0x0F, 15, 0xFC)
        );
        assert_eq!(gmax.to_gain_q8(), 62_195);

        // Normalization clamps out-of-range fields and aligns fractional bits [7:2].
        let raw = GainRegs {
            ana_coarse_idx: 99,
            col_gain: 0x0F,
            dig_gain_int: 0,
            dig_gain_frac: 0xFF,
        };
        assert_eq!(
            raw.normalize(),
            GainRegs {
                ana_coarse_idx: 16,
                col_gain: 0x0F,
                dig_gain_int: 1,
                dig_gain_frac: 0xFC,
            }
        );
    }

    #[test]
    fn div_helpers_match_exact_quotients() {
        assert_eq!(div_u64_by_u16(0, 123), 0);
        assert_eq!(div_u64_by_u16(123, 0), 0);
        assert_eq!(div_u64_by_u16(74_250_000_000, 2_200), 33_750_000);
        assert_eq!(div_u64_by_1_000_000(74_250_000_000), 74_250);
        assert_eq!(div_u64_fallback(74_250_000_000, 37_125_000), 2_000);
        assert_eq!(div_u64_fallback(42, 0), 0);
    }
}
