//! Generic, board-agnostic OmniVision OV7670 VGA (`640x480`) 30 FPS parallel DVP CMOS image
//! sensor driver over SCCB / I2C (`0x21`, 8-bit register addresses and 8-bit values).
//!
//! Status: `untested on board`.
//!
//! Supports `VGA 640x480`, `QVGA 320x240`, `QQVGA 160x120`, and `CIF 352x288` resolutions across
//! `RGB565`, `YUV422` (`YUYV`), `RAW8` Bayer, and `RGB444` pixel formats, software sleep/standby,
//! manual vs automatic exposure/gain/white-balance (`AEC`/`AGC`/`AWB`), 16-bit exposure control
//! (`AECHH`/`AECH`/`COM1`), coarse/fine analog gain (`GAIN`), dummy-line frame-rate control
//! (`DM_LNL`/`DM_LNH`), horizontal mirror / vertical flip (`MVFP`), built-in color-bar test
//! patterns, and caller-supplied initialization tables via [`Ov7670::init_with_table`]. All
//! exposure, VTS, frame-rate, and gain math uses pure 32-bit integer arithmetic with zero
//! floating-point codegen, zero `__udivdi3`, and zero steady-state heap allocations. Implements
//! [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, 7-bit SCCB address (`0x21`), chip ID (`PID 0x0A = 0x76`, `VER 0x0B =
//! 0x73`), `COM2` soft sleep (`0x09`), `COM7` format/reset (`0x12`), `COM8` AEC/AGC/AWB (`0x13`),
//! `MVFP` flips (`0x1E`), scaling registers (`0x70..=0x73`), and dummy-line registers
//! (`0x92`/`0x93`) are transcribed from the OmniVision OV7670 Datasheet (v1.4) and Linux
//! `drivers/media/i2c/ov7670.c`.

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

/// Default 7-bit SCCB / I2C address of the OV7670 (8-bit `0x42` write / `0x43` read).
pub const DEFAULT_ADDRESS: u8 = 0x21;

/// Expected 16-bit chip ID (`PID 0x0A = 0x76`, `VER 0x0B = 0x73`).
pub const CHIP_ID: u16 = 0x7673;

/// Full active array width (`640`).
pub const ARRAY_WIDTH: u16 = 640;
/// Full active array height (`480`).
pub const ARRAY_HEIGHT: u16 = 480;

/// Nominal 30 FPS VGA internal pixel clock rate in Hz (`12 MHz` = `24 MHz XCLK / 2`).
pub const PIXEL_RATE_12MHZ_HZ: u32 = 12_000_000;
/// Full-speed internal pixel clock rate in Hz (`24 MHz` = `24 MHz XCLK / 1`).
pub const PIXEL_RATE_24MHZ_HZ: u32 = 24_000_000;

/// Standard VGA horizontal line length (`HTS = 784` pixel clocks).
pub const DEFAULT_HTS: u16 = 784;
/// Standard VGA base vertical total lines (`VTS = 510` lines -> `30.01 FPS` at `12 MHz`).
pub const BASE_VTS: u16 = 510;
/// Maximum dummy lines (`0xFFFF - BASE_VTS`).
pub const MAX_DUMMY_LINES: u16 = u16::MAX - BASE_VTS;

/// Minimum exposure in whole lines (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Minimum `GAIN` (`0x00`) register value (`0x00` = `1.0x`).
pub const GAIN_MIN: u8 = 0x00;
/// Maximum `GAIN` (`0x00`) register value (`0xFF` = `31.0x`).
pub const GAIN_MAX: u8 = 0xFF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// OmniVision OV7670 8-bit register map (Datasheet v1.4 & Linux `ov7670.c`).
pub mod reg {
    /// AGC gain control (`[7:4]` 4 octave doublers, `[3:0]` fine `1/16x` step).
    pub const GAIN: u8 = 0x00;
    /// Vertical frame control (`VREF`).
    pub const VREF: u8 = 0x03;
    /// Common control 1 (`[1:0]` = `AEC[1:0]` exposure LSBs).
    pub const COM1: u8 = 0x04;
    /// Exposure value high 6 bits (`[5:0]` = `AEC[15:10]`).
    pub const AECHH: u8 = 0x07;
    /// Common control 2 (`bit 4` = soft sleep, `[1:0]` = drive strength).
    pub const COM2: u8 = 0x09;
    /// Product ID MSB (`0x76`).
    pub const PID: u8 = 0x0A;
    /// Product ID LSB / version (`0x73`).
    pub const VER: u8 = 0x0B;
    /// Common control 3 (`bit 3` scale enable, `bit 2` DCW enable).
    pub const COM3: u8 = 0x0C;
    /// Exposure value middle 8 bits (`AEC[9:2]`).
    pub const AECH: u8 = 0x10;
    /// Internal clock prescaler (`[5:0]` divisor, `bit 6` direct external clock).
    pub const CLKRC: u8 = 0x11;
    /// Common control 7 (reset, resolution hints, pixel format, sensor colorbar).
    pub const COM7: u8 = 0x12;
    /// Common control 8 (fast AEC/AGC, AGC/AWB/AEC enable).
    pub const COM8: u8 = 0x13;
    /// Common control 9 (AGC gain ceiling `[6:4]`).
    pub const COM9: u8 = 0x14;
    /// Common control 10 (PCLK/HREF/VSYNC polarity).
    pub const COM10: u8 = 0x15;
    /// Mirror / vertical flip (`bit 5` mirror, `bit 4` vflip).
    pub const MVFP: u8 = 0x1E;
    /// Line buffer test option (`TSLB`).
    pub const TSLB: u8 = 0x3A;
    /// Common control 13 (gamma, UV saturation, UV swap).
    pub const COM13: u8 = 0x3D;
    /// Common control 14 (DCW & scaling PCLK control, manual scaling).
    pub const COM14: u8 = 0x3E;
    /// Common control 15 (data range `[7:6]`, RGB565/555 `[5:4]`).
    pub const COM15: u8 = 0x40;
    /// Common control 17 (`bit 3` DSP color bar enable).
    pub const COM17: u8 = 0x42;
    /// Horizontal scale factor & test pattern bit 0 (`bit 7`).
    pub const SCALING_XSC: u8 = 0x70;
    /// Vertical scale factor & test pattern bit 1 (`bit 7`).
    pub const SCALING_YSC: u8 = 0x71;
    /// DCW horizontal/vertical downsampling control.
    pub const SCALING_DCWCTR: u8 = 0x72;
    /// Scaling PCLK divider (`0xF0` /1, `0xF1` /2, `0xF2` /4).
    pub const SCALING_PCLK_DIV: u8 = 0x73;
    /// RGB444 control (`bit 1` enable).
    pub const RGB444: u8 = 0x8C;
    /// Dummy lines inserted after active frame (low byte).
    pub const DM_LNL: u8 = 0x92;
    /// Dummy lines inserted after active frame (high byte).
    pub const DM_LNH: u8 = 0x93;
    /// Pixel clock delay for scaling (`0x02` nominal).
    pub const SCALING_PCLK_DELAY: u8 = 0xA2;

    /// `COM2` soft sleep / standby bit (`bit 4`).
    pub const COM2_SOFT_SLEEP: u8 = 1 << 4;
    /// `COM2` nominal 2x output drive strength (`0x01`).
    pub const COM2_DRIVE_2X: u8 = 0x01;

    /// `COM3` enable scaling (`bit 3`).
    pub const COM3_SCALE_EN: u8 = 1 << 3;
    /// `COM3` enable DCW (`bit 2`).
    pub const COM3_DCW_EN: u8 = 1 << 2;

    /// `COM7` SCCB soft reset (`bit 7`).
    pub const COM7_RESET: u8 = 1 << 7;
    /// `COM7` CIF output selection (`bit 5`).
    pub const COM7_FMT_CIF: u8 = 1 << 5;
    /// `COM7` QVGA output selection (`bit 4`).
    pub const COM7_FMT_QVGA: u8 = 1 << 4;
    /// `COM7` RGB output selection (`bit 2`).
    pub const COM7_RGB: u8 = 1 << 2;
    /// `COM7` color bar enable (`bit 1`).
    pub const COM7_COLORBAR: u8 = 1 << 1;
    /// `COM7` raw Bayer output selection (`bit 0`).
    pub const COM7_BAYER: u8 = 1 << 0;

    /// `COM8` fast AEC/AGC + unlimited step + banding filter base (`0xE0`).
    pub const COM8_BASE: u8 = 0xE0;
    /// `COM8` AGC enable (`bit 2`).
    pub const COM8_AGC: u8 = 1 << 2;
    /// `COM8` AWB enable (`bit 1`).
    pub const COM8_AWB: u8 = 1 << 1;
    /// `COM8` AEC enable (`bit 0`).
    pub const COM8_AEC: u8 = 1 << 0;

    /// `MVFP` horizontal mirror (`bit 5`).
    pub const MVFP_MIRROR: u8 = 1 << 5;
    /// `MVFP` vertical flip (`bit 4`).
    pub const MVFP_VFLIP: u8 = 1 << 4;

    /// `COM15` full `00..FF` output range (`0xC0`).
    pub const COM15_R00FF: u8 = 0xC0;
    /// `COM15` RGB565 output mode (`0x10`).
    pub const COM15_RGB565: u8 = 0x10;

    /// `COM17` DSP color bar enable (`bit 3`).
    pub const COM17_CBAR: u8 = 1 << 3;

    /// `SCALING_XSC` nominal horizontal scale value (`0x3A`).
    pub const SCALING_XSC_BASE: u8 = 0x3A;
    /// `SCALING_YSC` nominal vertical scale value (`0x35`).
    pub const SCALING_YSC_BASE: u8 = 0x35;
    /// `SCALING_XSC`/`SCALING_YSC` test pattern select bit (`bit 7`).
    pub const SCALING_TEST_BIT: u8 = 1 << 7;

    /// `RGB444` enable bit (`bit 1`).
    pub const RGB444_ENABLE: u8 = 1 << 1;
}

/// One 8-bit register address / 8-bit value pair for initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 8-bit SCCB register address.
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

/// Output pixel format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 16-bit RGB565 (`COM7_RGB`, `COM15_RGB565 | COM15_R00FF`).
    #[default]
    Rgb565,
    /// 16-bit YUV 4:2:2 (`YUYV`).
    Yuv422,
    /// 8-bit raw Bayer (`COM7_BAYER`).
    RawBayer,
    /// 12-bit RGB444 (`COM7_RGB`, `RGB444_ENABLE`).
    Rgb444,
}

/// Built-in OV7670 output resolutions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full VGA `640x480` @ 30.0 FPS (`12 MHz` internal pixel clock, `HTS = 784`, `VTS = 510`).
    #[default]
    Vga640x480,
    /// 2x2 downsampled QVGA `320x240` @ 30.0 FPS (`DCW /2`, `PCLK_DIV /2`).
    Qvga320x240,
    /// 4x4 downsampled QQVGA `160x120` @ 30.0 FPS (`DCW /4`, `PCLK_DIV /4`).
    Qqvga160x120,
    /// CIF `352x288` @ 30.0 FPS (`COM7_FMT_CIF`).
    Cif352x288,
}

impl Mode {
    /// Returns timing and scaling metadata at `pixel_rate_hz`.
    pub const fn info_with_clock(self, pixel_rate_hz: u32) -> ModeInfo {
        match self {
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hts: DEFAULT_HTS,
                base_vts: BASE_VTS,
                pixel_rate_hz,
                com7_res_bits: 0x00,
                com3: 0x00,
                com14: 0x00,
                dcwctr: 0x11,
                pclk_div: 0xF0,
            },
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hts: DEFAULT_HTS,
                base_vts: BASE_VTS,
                pixel_rate_hz,
                com7_res_bits: reg::COM7_FMT_QVGA,
                com3: reg::COM3_DCW_EN,
                com14: 0x19,
                dcwctr: 0x11,
                pclk_div: 0xF1,
            },
            Self::Qqvga160x120 => ModeInfo {
                width: 160,
                height: 120,
                hts: DEFAULT_HTS,
                base_vts: BASE_VTS,
                pixel_rate_hz,
                com7_res_bits: 0x00,
                com3: reg::COM3_DCW_EN,
                com14: 0x1A,
                dcwctr: 0x22,
                pclk_div: 0xF2,
            },
            Self::Cif352x288 => ModeInfo {
                width: 352,
                height: 288,
                hts: DEFAULT_HTS,
                base_vts: BASE_VTS,
                pixel_rate_hz,
                com7_res_bits: reg::COM7_FMT_CIF,
                com3: reg::COM3_SCALE_EN | reg::COM3_DCW_EN,
                com14: 0x11,
                dcwctr: 0x11,
                pclk_div: 0xF1,
            },
        }
    }

    /// Returns metadata at the nominal `12 MHz` internal pixel clock (`24 MHz XCLK / 2`).
    pub const fn info(self) -> ModeInfo {
        self.info_with_clock(PIXEL_RATE_12MHZ_HZ)
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Horizontal total size (`HTS`) in pixel clocks (`784`).
    pub hts: u16,
    /// Base vertical total size (`VTS`) with zero dummy lines (`510`).
    pub base_vts: u16,
    /// Internal pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// Resolution hint bits for `COM7`.
    pub com7_res_bits: u8,
    /// `COM3` (`0x0C`) scaling/DCW flags.
    pub com3: u8,
    /// `COM14` (`0x3E`) manual scaling / PCLK divider setting.
    pub com14: u8,
    /// `SCALING_DCWCTR` (`0x72`) downsampling setting.
    pub dcwctr: u8,
    /// `SCALING_PCLK_DIV` (`0x73`) DSP clock divider setting.
    pub pclk_div: u8,
}

impl ModeInfo {
    /// Effective vertical total lines (`base_vts + dummy_lines`).
    pub const fn vts_for_dummy_lines(self, dummy_lines: u16) -> u16 {
        self.base_vts.saturating_add(dummy_lines)
    }

    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, u16::MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_12MHZ_HZ {
            let num = (exposure_us as u64) * 12u64;
            div_u64_by_u16(num.saturating_add((self.hts as u64) / 2), self.hts)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (exposure_us as u64) * 24u64;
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
        } else if lines > u16::MAX as u64 {
            u16::MAX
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_12MHZ_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(6), 12)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(12), 24)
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

    /// Returns `(min_vts, max_vts)` valid for this mode (`base_vts..=base_vts + MAX_DUMMY_LINES`).
    pub const fn vts_limits(self) -> (u16, u16) {
        (self.base_vts, self.base_vts.saturating_add(MAX_DUMMY_LINES))
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to [`Self::vts_limits`] (zero floats, zero `__udivdi3`).
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let (min_vts, max_vts) = self.vts_limits();
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return min_vts;
        }
        let lines = self.exposure_us_to_lines(target_period_us);
        if lines < min_vts {
            min_vts
        } else if lines > max_vts {
            max_vts
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the `VTS - EXPOSURE_MARGIN` hardware margin.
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

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for `dummy_lines`.
    pub const fn frame_rate_hz_x10(self, dummy_lines: u16) -> u32 {
        let vts = self.vts_for_dummy_lines(dummy_lines);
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

    /// Maximum achievable frame rate in tenths of a hertz (`dummy_lines = 0`).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(0)
    }

    /// Computes `dummy_lines` for target `fps_x10` (`Hz * 10`), clamped to `[0, MAX_DUMMY_LINES]`.
    pub const fn dummy_lines_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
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
        let min_vts = self.base_vts as u64;
        let max_vts = u16::MAX as u64;
        let clamped_vts = if vts < min_vts {
            min_vts
        } else if vts > max_vts {
            max_vts
        } else {
            vts
        };
        Some((clamped_vts as u16).saturating_sub(self.base_vts))
    }
}

const _: () = {
    let vga = Mode::Vga640x480.info();
    assert!(vga.frame_period_us(vga.base_vts) == 33_320);
    assert!(vga.budget_capped_exposure_lines(vga.base_vts, u32::MAX, 0) == 506);
    assert!(vga.max_exposure_us(vga.base_vts, 0) == 33_059);
    assert!(vga.max_exposure_us(vga.base_vts, 2_000) <= 31_320);
    assert!(vga.budget_capped_exposure_lines(vga.base_vts, 20_000, u32::MAX) == EXPOSURE_MIN);

    let qvga = Mode::Qvga320x240.info();
    assert!(qvga.frame_period_us(qvga.base_vts) == 33_320);
    let qqvga = Mode::Qqvga160x120.info();
    assert!(qqvga.frame_period_us(qqvga.base_vts) == 33_320);
    let cif = Mode::Cif352x288.info();
    assert!(cif.frame_period_us(cif.base_vts) == 33_320);

    let vga24 = Mode::Vga640x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
    assert!(vga24.frame_period_us(vga24.base_vts) == 16_660);
    assert!(vga24.budget_capped_exposure_lines(vga24.base_vts, u32::MAX, 0) == 506);
    assert!(vga24.max_exposure_us(vga24.base_vts, 0) == 16_529);
    assert!(vga24.max_exposure_us(vga24.base_vts, 1_500) <= 15_160);
};

/// Built-in OV7670 test pattern generator modes (`SCALING_XSC`/`SCALING_YSC` + `COM17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled,
    /// Shifting 1s bit test pattern (`SCALING_XSC[7] = 1, SCALING_YSC[7] = 0`).
    ShiftingOnes,
    /// 8-bar color bars (`SCALING_XSC[7] = 0, SCALING_YSC[7] = 1`).
    ColorBars,
    /// Fade-to-gray 8-bar color bars (`SCALING_XSC[7] = 1, SCALING_YSC[7] = 1`).
    FadeToGrayColorBars,
    /// DSP overlay 8-bar color bars (`COM17_CBAR`).
    DspColorBars,
}

/// Static sensor hardware configuration for [`Ov7670::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit SCCB / I2C address (`0x21` default).
    pub address: u8,
    /// Internal pixel clock rate in Hz (default `12_000_000` for 30 FPS VGA).
    pub pixel_rate_hz: u32,
    /// `CLKRC` (`0x11`) prescaler byte (`0x01` = divide by 2 -> 12 MHz from 24 MHz XCLK).
    pub clkrc: u8,
    /// Output pixel format (`Rgb565`, `Yuv422`, `RawBayer`, `Rgb444`).
    pub format: PixelFormat,
    /// Initial horizontal mirror (`MVFP_MIRROR`).
    pub hflip: bool,
    /// Initial vertical flip (`MVFP_VFLIP`).
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
            clkrc: 0x01,
            format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and `12 MHz` 30 FPS defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
            clkrc: 0x01,
            format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets the output [`PixelFormat`].
    pub const fn with_format(mut self, format: PixelFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets internal pixel clock rate and `CLKRC` prescaler register byte.
    pub const fn with_clock(mut self, pixel_rate_hz: u32, clkrc: u8) -> Self {
        self.pixel_rate_hz = pixel_rate_hz;
        self.clkrc = clkrc;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`, `7936` = `31.0x`) into
/// an OV7670 `GAIN` (`0x00`) register byte `(coarse_bits << 4) | fine`, where
/// `gain = 2^oct * (1 + fine / 16)` (`0x00..=0xFF`).
pub const fn gain_q8_to_reg(gain_q8: u16) -> u8 {
    if gain_q8 <= 256 {
        return GAIN_MIN;
    }
    let target = gain_q8 as u32;
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while oct < 4 && (base << 1) <= target {
        oct += 1;
        base <<= 1;
    }
    let coarse = ((1u32 << oct) - 1) as u8;
    let rem = target - base;
    let fine = ((rem << 4) + (base >> 1)) / base;
    if fine >= 16 {
        if oct < 4 {
            (((1u32 << (oct + 1)) - 1) as u8) << 4
        } else {
            GAIN_MAX
        }
    } else {
        (coarse << 4) | (fine as u8)
    }
}

/// Converts an OV7670 `GAIN` (`0x00`) register byte back into a Q8.8 linear gain (`256` = `1.0x`).
pub const fn gain_reg_to_q8(reg_val: u8) -> u16 {
    let coarse_bits = (reg_val >> 4) & 0x0F;
    let oct = coarse_bits.count_ones();
    let fine = (reg_val & 0x0F) as u32;
    let base = 256u32 << oct;
    (base + ((base * fine) >> 4)) as u16
}

/// Splits a 16-bit exposure line count into `(aechh_bits5_0, aech_bits7_0, com1_bits1_0)`.
pub const fn pack_exposure_lines(lines: u16) -> (u8, u8, u8) {
    let aechh = ((lines >> 10) & 0x3F) as u8;
    let aech = ((lines >> 2) & 0xFF) as u8;
    let com1 = (lines & 0x03) as u8;
    (aechh, aech, com1)
}

/// Generic OmniVision OV7670 VGA parallel DVP CMOS camera driver.
#[derive(Debug)]
pub struct Ov7670<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    format: PixelFormat,
    dummy_lines: u16,
    exposure_lines: u16,
    gain_reg: u8,
    aec_enabled: bool,
    agc_enabled: bool,
    awb_enabled: bool,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov7670<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or
    /// `config.pixel_rate_hz == 0`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) || config.pixel_rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Vga640x480.info_with_clock(config.pixel_rate_hz);
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            format: config.format,
            dummy_lines: 0,
            exposure_lines: mode.base_vts - EXPOSURE_MARGIN,
            gain_reg: GAIN_MIN,
            aec_enabled: false,
            agc_enabled: false,
            awb_enabled: false,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x21`, 30 FPS RGB565 defaults).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Vga640x480.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
                clkrc: 0x01,
                format: PixelFormat::Rgb565,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            format: PixelFormat::Rgb565,
            dummy_lines: 0,
            exposure_lines: mode.base_vts - EXPOSURE_MARGIN,
            gain_reg: GAIN_MIN,
            aec_enabled: false,
            agc_enabled: false,
            awb_enabled: false,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit SCCB / I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the active [`PixelFormat`].
    pub const fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// Returns the current dummy lines (`DM_LNL`/`DM_LNH`).
    pub const fn dummy_lines(&self) -> u16 {
        self.dummy_lines
    }

    /// Returns the current vertical total lines (`base_vts + dummy_lines`).
    pub const fn vts(&self) -> u16 {
        self.mode.vts_for_dummy_lines(self.dummy_lines)
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts())
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts(), vblank_guard_us)
    }

    /// Returns the current 16-bit exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `GAIN` (`0x00`) register byte.
    pub const fn gain_reg(&self) -> u8 {
        self.gain_reg
    }

    /// Returns `(aec_enabled, agc_enabled, awb_enabled)`.
    pub const fn auto_controls(&self) -> (bool, bool, bool) {
        (self.aec_enabled, self.agc_enabled, self.awb_enabled)
    }

    /// Returns whether horizontal mirror is enabled.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Returns whether vertical flip is enabled.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns whether parallel output streaming is active (not in soft sleep).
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
        let max = self.vts().saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn com7_byte(&self) -> u8 {
        let fmt = match self.format {
            PixelFormat::Rgb565 | PixelFormat::Rgb444 => reg::COM7_RGB,
            PixelFormat::Yuv422 => 0x00,
            PixelFormat::RawBayer => reg::COM7_BAYER,
        };
        self.mode.com7_res_bits | fmt
    }

    const fn com15_byte(&self) -> u8 {
        match self.format {
            PixelFormat::Rgb565 => reg::COM15_R00FF | reg::COM15_RGB565,
            PixelFormat::Yuv422 | PixelFormat::RawBayer | PixelFormat::Rgb444 => reg::COM15_R00FF,
        }
    }

    const fn rgb444_byte(&self) -> u8 {
        match self.format {
            PixelFormat::Rgb444 => reg::RGB444_ENABLE,
            _ => 0x00,
        }
    }

    const fn com8_byte(&self) -> u8 {
        let mut v = reg::COM8_BASE;
        if self.agc_enabled {
            v |= reg::COM8_AGC;
        }
        if self.awb_enabled {
            v |= reg::COM8_AWB;
        }
        if self.aec_enabled {
            v |= reg::COM8_AEC;
        }
        v
    }

    const fn mvfp_byte(&self) -> u8 {
        let mut v = 0u8;
        if self.hflip {
            v |= reg::MVFP_MIRROR;
        }
        if self.vflip {
            v |= reg::MVFP_VFLIP;
        }
        v
    }

    const fn test_pattern_regs(pattern: TestPattern) -> (u8, u8, u8) {
        match pattern {
            TestPattern::Disabled => (reg::SCALING_XSC_BASE, reg::SCALING_YSC_BASE, 0x00),
            TestPattern::ShiftingOnes => (
                reg::SCALING_XSC_BASE | reg::SCALING_TEST_BIT,
                reg::SCALING_YSC_BASE,
                0x00,
            ),
            TestPattern::ColorBars => (
                reg::SCALING_XSC_BASE,
                reg::SCALING_YSC_BASE | reg::SCALING_TEST_BIT,
                0x00,
            ),
            TestPattern::FadeToGrayColorBars => (
                reg::SCALING_XSC_BASE | reg::SCALING_TEST_BIT,
                reg::SCALING_YSC_BASE | reg::SCALING_TEST_BIT,
                0x00,
            ),
            TestPattern::DspColorBars => (
                reg::SCALING_XSC_BASE,
                reg::SCALING_YSC_BASE,
                reg::COM17_CBAR,
            ),
        }
    }
}

impl<I> SensorTimingInfo for Ov7670<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_12MHZ_HZ => (24_000_000, 1, 1, 2),
            PIXEL_RATE_24MHZ_HZ => (24_000_000, 1, 1, 1),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.format {
            PixelFormat::Rgb565 | PixelFormat::Yuv422 => 16,
            PixelFormat::Rgb444 => 12,
            PixelFormat::RawBayer => 8,
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: self.mode.hts,
            vts: self.vts(),
            active_height: self.mode.height,
            bpp,
            lanes: 1,
        }
    }
}

impl<I: I2c> Ov7670<I> {
    /// Reads the 16-bit chip ID (`PID 0x0A`, `VER 0x0B`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let pid = self.read_reg(reg::PID)?;
        let ver = self.read_reg(reg::VER)?;
        Ok(u16::from_be_bytes([pid, ver]))
    }

    /// Verifies [`CHIP_ID`] (`0x7673`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Asserts SCCB soft reset (`COM7 = 0x80`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::COM7, reg::COM7_RESET)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures clock, format, resolution scaling, flips, manual
    /// exposure/gain, and enters soft-sleep standby (`streaming = false`).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.dummy_lines = 0;
        self.exposure_lines = self.clamped_exposure(info.base_vts - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.aec_enabled = false;
        self.agc_enabled = false;
        self.awb_enabled = false;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg(reg::CLKRC, self.config.clkrc)?;
        self.write_reg(reg::COM7, self.com7_byte())?;
        self.write_reg(reg::COM15, self.com15_byte())?;
        self.write_reg(reg::RGB444, self.rgb444_byte())?;
        self.write_reg(reg::COM3, info.com3)?;
        self.write_reg(reg::COM14, info.com14)?;
        self.write_reg(reg::SCALING_XSC, reg::SCALING_XSC_BASE)?;
        self.write_reg(reg::SCALING_YSC, reg::SCALING_YSC_BASE)?;
        self.write_reg(reg::SCALING_DCWCTR, info.dcwctr)?;
        self.write_reg(reg::SCALING_PCLK_DIV, info.pclk_div)?;
        self.write_reg(reg::SCALING_PCLK_DELAY, 0x02)?;
        self.write_reg(reg::TSLB, 0x04)?;
        self.write_reg(reg::COM13, 0x88)?;
        self.write_reg(reg::COM17, 0x00)?;
        self.write_reg(reg::MVFP, self.mvfp_byte())?;
        self.write_reg(reg::COM8, self.com8_byte())?;
        self.write_dummy_lines_raw(0)?;
        self.write_exposure_raw(self.exposure_lines)?;
        self.write_reg(reg::GAIN, self.gain_reg)?;
        self.write_reg(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)?;
        self.configured = true;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied register table verbatim, applies `mode`
    /// metadata & flips, and leaves the sensor in soft-sleep standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.dummy_lines = 0;
        self.exposure_lines = self.clamped_exposure(mode.base_vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_reg(reg::MVFP, self.mvfp_byte())?;
        self.write_reg(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)?;
        self.configured = true;
        Ok(())
    }

    /// Wakes from soft sleep and starts parallel DVP streaming (`COM2 = COM2_DRIVE_2X`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::COM2, reg::COM2_DRIVE_2X)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops streaming and enters soft sleep (`COM2 = COM2_SOFT_SLEEP | COM2_DRIVE_2X`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)?;
        self.streaming = false;
        Ok(())
    }

    /// Updates output [`PixelFormat`] (`COM7`, `COM15`, `RGB444`).
    pub fn set_pixel_format(&mut self, format: PixelFormat) -> Result<()> {
        let prev = self.format;
        self.format = format;
        let res = self
            .write_reg(reg::COM7, self.com7_byte())
            .and_then(|()| self.write_reg(reg::COM15, self.com15_byte()))
            .and_then(|()| self.write_reg(reg::RGB444, self.rgb444_byte()));
        if res.is_err() {
            self.format = prev;
        }
        res
    }

    /// Sets dummy lines (`DM_LNL`/`DM_LNH`), re-clamping exposure if `VTS` shrinks.
    pub fn set_dummy_lines(&mut self, dummy_lines: u16) -> Result<u16> {
        let clamped = dummy_lines.min(MAX_DUMMY_LINES);
        self.write_dummy_lines_raw(clamped)?;
        self.dummy_lines = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_exposure_raw(exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts dummy lines for target `fps_x10` (`Hz * 10`, e.g. `150` = `15.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_dummy = self
            .mode
            .dummy_lines_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_dummy_lines(target_dummy)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets 16-bit manual exposure in whole lines (`AECHH`, `AECH`, `COM1[1:0]`).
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
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Sets raw `GAIN` (`0x00`) register byte.
    pub fn set_gain_reg(&mut self, reg_val: u8) -> Result<u8> {
        self.write_reg(reg::GAIN, reg_val)?;
        self.gain_reg = reg_val;
        Ok(reg_val)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain_reg(reg_val)?;
        Ok(gain_reg_to_q8(reg_val))
    }

    /// Enables or disables on-chip automatic exposure (`AEC`), gain (`AGC`), and white balance (`AWB`).
    pub fn set_auto_controls(&mut self, aec: bool, agc: bool, awb: bool) -> Result<()> {
        let prev = (self.aec_enabled, self.agc_enabled, self.awb_enabled);
        self.aec_enabled = aec;
        self.agc_enabled = agc;
        self.awb_enabled = awb;
        let res = self.write_reg(reg::COM8, self.com8_byte());
        if res.is_err() {
            self.aec_enabled = prev.0;
            self.agc_enabled = prev.1;
            self.awb_enabled = prev.2;
        }
        res
    }

    /// Sets horizontal mirror (`MVFP` bit 5) with rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg(reg::MVFP, self.mvfp_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Sets vertical flip (`MVFP` bit 4) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::MVFP, self.mvfp_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in test pattern (`SCALING_XSC`, `SCALING_YSC`, `COM17`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        let (xsc, ysc, com17) = Self::test_pattern_regs(pattern);
        self.write_reg(reg::SCALING_XSC, xsc)?;
        self.write_reg(reg::SCALING_YSC, ysc)?;
        self.write_reg(reg::COM17, com17)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register value at 8-bit `register`.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to 8-bit `register`.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_dummy_lines_raw(&mut self, dummy_lines: u16) -> Result<()> {
        let [hi, lo] = dummy_lines.to_be_bytes();
        self.write_reg(reg::DM_LNL, lo)?;
        self.write_reg(reg::DM_LNH, hi)
    }

    fn write_exposure_raw(&mut self, lines: u16) -> Result<()> {
        let (aechh, aech, com1) = pack_exposure_lines(lines);
        self.write_reg(reg::AECHH, aechh)?;
        self.write_reg(reg::AECH, aech)?;
        self.write_reg(reg::COM1, com1)
    }
}

impl<I: I2c> CameraControl for Ov7670<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov7670::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov7670::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov7670::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov7670::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov7670::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov7670::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov7670::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov7670<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov7670::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov7670::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov7670::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov7670<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Ov7670::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_dummy = self.set_dummy_lines(clamped.saturating_sub(self.mode.base_vts))?;
        Ok(self.mode.vts_for_dummy_lines(applied_dummy))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov7670<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let pid = self.read_reg_async(reg::PID).await?;
        let ver = self.read_reg_async(reg::VER).await?;
        Ok(u16::from_be_bytes([pid, ver]))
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
        self.write_reg_async(reg::COM7, reg::COM7_RESET).await?;
        self.configured = false;
        self.streaming = false;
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
        self.dummy_lines = 0;
        self.exposure_lines = self.clamped_exposure(info.base_vts - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.aec_enabled = false;
        self.agc_enabled = false;
        self.awb_enabled = false;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg_async(reg::CLKRC, self.config.clkrc).await?;
        self.write_reg_async(reg::COM7, self.com7_byte()).await?;
        self.write_reg_async(reg::COM15, self.com15_byte()).await?;
        self.write_reg_async(reg::RGB444, self.rgb444_byte())
            .await?;
        self.write_reg_async(reg::COM3, info.com3).await?;
        self.write_reg_async(reg::COM14, info.com14).await?;
        self.write_reg_async(reg::SCALING_XSC, reg::SCALING_XSC_BASE)
            .await?;
        self.write_reg_async(reg::SCALING_YSC, reg::SCALING_YSC_BASE)
            .await?;
        self.write_reg_async(reg::SCALING_DCWCTR, info.dcwctr)
            .await?;
        self.write_reg_async(reg::SCALING_PCLK_DIV, info.pclk_div)
            .await?;
        self.write_reg_async(reg::SCALING_PCLK_DELAY, 0x02).await?;
        self.write_reg_async(reg::TSLB, 0x04).await?;
        self.write_reg_async(reg::COM13, 0x88).await?;
        self.write_reg_async(reg::COM17, 0x00).await?;
        self.write_reg_async(reg::MVFP, self.mvfp_byte()).await?;
        self.write_reg_async(reg::COM8, self.com8_byte()).await?;
        self.write_dummy_lines_raw_async(0).await?;
        self.write_exposure_raw_async(self.exposure_lines).await?;
        self.write_reg_async(reg::GAIN, self.gain_reg).await?;
        self.write_reg_async(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)
            .await?;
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
        self.soft_reset_async(delay).await?;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.dummy_lines = 0;
        self.exposure_lines = self.clamped_exposure(mode.base_vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_reg_async(reg::MVFP, self.mvfp_byte()).await?;
        self.write_reg_async(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)
            .await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::COM2, reg::COM2_DRIVE_2X).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::COM2, reg::COM2_SOFT_SLEEP | reg::COM2_DRIVE_2X)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: PixelFormat) -> Result<()> {
        let prev = self.format;
        self.format = format;
        let res = async {
            self.write_reg_async(reg::COM7, self.com7_byte()).await?;
            self.write_reg_async(reg::COM15, self.com15_byte()).await?;
            self.write_reg_async(reg::RGB444, self.rgb444_byte()).await
        }
        .await;
        if res.is_err() {
            self.format = prev;
        }
        res
    }

    /// Async twin of [`set_dummy_lines`](Self::set_dummy_lines).
    pub async fn set_dummy_lines_async(&mut self, dummy_lines: u16) -> Result<u16> {
        let clamped = dummy_lines.min(MAX_DUMMY_LINES);
        self.write_dummy_lines_raw_async(clamped).await?;
        self.dummy_lines = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_exposure_raw_async(exp).await?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_dummy = self
            .mode
            .dummy_lines_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_dummy_lines_async(target_dummy).await?;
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
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_reg`](Self::set_gain_reg).
    pub async fn set_gain_reg_async(&mut self, reg_val: u8) -> Result<u8> {
        self.write_reg_async(reg::GAIN, reg_val).await?;
        self.gain_reg = reg_val;
        Ok(reg_val)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain_reg_async(reg_val).await?;
        Ok(gain_reg_to_q8(reg_val))
    }

    /// Async twin of [`set_auto_controls`](Self::set_auto_controls).
    pub async fn set_auto_controls_async(&mut self, aec: bool, agc: bool, awb: bool) -> Result<()> {
        let prev = (self.aec_enabled, self.agc_enabled, self.awb_enabled);
        self.aec_enabled = aec;
        self.agc_enabled = agc;
        self.awb_enabled = awb;
        let res = self.write_reg_async(reg::COM8, self.com8_byte()).await;
        if res.is_err() {
            self.aec_enabled = prev.0;
            self.agc_enabled = prev.1;
            self.awb_enabled = prev.2;
        }
        res
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg_async(reg::MVFP, self.mvfp_byte()).await;
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg_async(reg::MVFP, self.mvfp_byte()).await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        let (xsc, ysc, com17) = Self::test_pattern_regs(pattern);
        self.write_reg_async(reg::SCALING_XSC, xsc).await?;
        self.write_reg_async(reg::SCALING_YSC, ysc).await?;
        self.write_reg_async(reg::COM17, com17).await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_dummy_lines_raw_async(&mut self, dummy_lines: u16) -> Result<()> {
        let [hi, lo] = dummy_lines.to_be_bytes();
        self.write_reg_async(reg::DM_LNL, lo).await?;
        self.write_reg_async(reg::DM_LNH, hi).await
    }

    async fn write_exposure_raw_async(&mut self, lines: u16) -> Result<()> {
        let (aechh, aech, com1) = pack_exposure_lines(lines);
        self.write_reg_async(reg::AECHH, aechh).await?;
        self.write_reg_async(reg::AECH, aech).await?;
        self.write_reg_async(reg::COM1, com1).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov7670<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov7670::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov7670::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov7670::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov7670::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov7670::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov7670::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov7670::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov7670<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov7670::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov7670::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov7670::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov7670<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Ov7670::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_dummy = self
            .set_dummy_lines_async(clamped.saturating_sub(self.mode.base_vts))
            .await?;
        Ok(self.mode.vts_for_dummy_lines(applied_dummy))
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
    fn mode_fps_exposure_and_octave_gain_are_exact_integer() {
        let vga = Mode::Vga640x480.info();
        // 12_000_000 / (784 * 510) = 30.012 -> 300 (30.0 fps)
        assert_eq!(vga.max_fps_x10(), 300);
        // 15.0 fps -> vts = round(12_000_000 / (784 * 15)) = 1020 -> dummy_lines = 510
        assert_eq!(vga.dummy_lines_for_fps_x10(150), Some(510));
        assert_eq!(vga.frame_rate_hz_x10(510), 150);
        assert_eq!(vga.dummy_lines_for_fps_x10(0), None);

        // Exposure: 100 lines @ 784 / 12 MHz = 6533.33 us -> 6533 us
        assert_eq!(vga.lines_to_exposure_us(100), 6_533);
        assert_eq!(vga.exposure_us_to_lines(6_533), 100);

        // 24 MHz clock: 100 lines @ 784 / 24 MHz = 3266.67 us -> 3267 us
        let vga24 = Mode::Vga640x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
        assert_eq!(vga24.lines_to_exposure_us(100), 3_267);
        assert_eq!(vga24.exposure_us_to_lines(3_267), 100);

        // Exposure register packing
        assert_eq!(pack_exposure_lines(0x1237), (0x04, 0x8D, 0x03));

        // Octave + fine analog gain encoding/decoding
        assert_eq!(gain_q8_to_reg(0), 0x00);
        assert_eq!(gain_q8_to_reg(256), 0x00); // 1.0x
        assert_eq!(gain_q8_to_reg(384), 0x08); // 1.5x
        assert_eq!(gain_q8_to_reg(512), 0x10); // 2.0x
        assert_eq!(gain_q8_to_reg(1_024), 0x30); // 4.0x
        assert_eq!(gain_q8_to_reg(2_048), 0x70); // 8.0x
        assert_eq!(gain_q8_to_reg(4_096), 0xF0); // 16.0x
        assert_eq!(gain_q8_to_reg(u16::MAX), 0xFF); // 31.0x
        assert_eq!(gain_reg_to_q8(0x00), 256);
        assert_eq!(gain_reg_to_q8(0x10), 512);
        assert_eq!(gain_reg_to_q8(0x30), 1_024);
        assert_eq!(gain_reg_to_q8(0x70), 2_048);
        assert_eq!(gain_reg_to_q8(0xF0), 4_096);
        assert_eq!(gain_reg_to_q8(0xFF), 7_936);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes_and_clocks() {
        for mode in [
            Mode::Vga640x480,
            Mode::Qvga320x240,
            Mode::Qqvga160x120,
            Mode::Cif352x288,
        ] {
            for clock in [PIXEL_RATE_12MHZ_HZ, PIXEL_RATE_24MHZ_HZ] {
                let info = mode.info_with_clock(clock);
                let vts = info.base_vts;
                let period_us = info.frame_period_us(vts);
                let expected_period = if clock == PIXEL_RATE_12MHZ_HZ {
                    33_320
                } else {
                    16_660
                };
                assert_eq!(period_us, expected_period);

                let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
                assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
                assert_eq!(
                    info.max_exposure_us(vts, 0),
                    info.lines_to_exposure_us(lines_0)
                );

                let guard_us = 2_000;
                let lines_guarded = info.budget_capped_exposure_lines(vts, 100_000, guard_us);
                let actual_us = info.lines_to_exposure_us(lines_guarded);
                assert!(actual_us <= period_us - guard_us);
                assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

                // Under-budget request passes through untouched.
                let small_lines = info.budget_capped_exposure_lines(vts, 6_533, guard_us);
                assert_eq!(small_lines, info.exposure_us_to_lines(6_533));

                // Guard larger than frame period clamps cleanly to EXPOSURE_MIN.
                assert_eq!(
                    info.budget_capped_exposure_lines(vts, 10_000, period_us + 100),
                    EXPOSURE_MIN
                );
                // Degenerate tiny VTS stays safe.
                assert_eq!(
                    info.budget_capped_exposure_lines(2, 10_000, 0),
                    EXPOSURE_MIN
                );
            }
        }
    }
}
