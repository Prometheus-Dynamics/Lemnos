//! Generic, board-agnostic Sony IMX219 8 MP 2-lane MIPI-CSI camera sensor driver over I2C
//! (16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the sensor's I2C registers. Power rails (`VANA` 2.8 V, `VDIG` 1.8 V,
//! `VDDL` 1.2 V), 24 MHz external clock (`XCLK`), reset/enable pin (`XCLR`, minimum 6.2 ms settle
//! before exiting standby), and MIPI-CSI receiver setup belong to the board crate.
//!
//! Register addresses, chip ID (`0x0219`), 2-lane MIPI-CSI PLL table (24 MHz `XCLK` -> 182.4 MHz
//! pixel clock, 456 MHz link frequency), mode crop/binning geometry (`640x480`, `1280x720`,
//! `1640x1232`, `1920x1080`, `3280x2464` in RAW8 and RAW10), LP-11 standby kick, exposure/gain
//! encodings, orientation flips, and test-pattern codes follow the Sony IMX219 datasheet and
//! upstream Linux kernel v6.12 (`drivers/media/i2c/imx219.c`, with the mainline symmetrical
//! binning fix for `1920x1080`).

#![no_std]

mod modes;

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

/// Default 7-bit I2C address of the Sony IMX219.
pub const DEFAULT_ADDRESS: u8 = 0x10;

/// Expected 16-bit chip ID read from `CHIP_ID_H` (`0x0000`) and `CHIP_ID_L` (`0x0001`).
pub const CHIP_ID: u16 = 0x0219;

/// Required external clock frequency (`XCLK`) in Hz for the built-in 2-lane PLL table.
pub const XCLK_HZ: u32 = 24_000_000;

/// Nominal 2-lane pixel rate in Hz (Linux v6.12 `IMX219_PIXEL_RATE`).
pub const PIXEL_RATE_2LANE_HZ: u32 = 182_400_000;

/// Nominal 2-lane MIPI CSI-2 link frequency in Hz (Linux v6.12 `IMX219_DEFAULT_LINK_FREQ`).
pub const LINK_FREQ_2LANE_HZ: u32 = 456_000_000;

/// Default horizontal line length (`LINE_LENGTH_A`) in pixels (Linux v6.12 `IMX219_PPL_DEFAULT`).
pub const LINE_LENGTH_DEFAULT: u16 = 3448;

/// Minimum exposure in lines (Linux v6.12 `IMX219_EXPOSURE_MIN`).
pub const EXPOSURE_MIN: u16 = 4;

/// Default exposure in lines (Linux v6.12 `IMX219_EXPOSURE_DEFAULT`).
pub const EXPOSURE_DEFAULT: u16 = 0x0640;

/// Minimum line margin between `VTS` and maximum exposure (`vts - EXPOSURE_OFFSET`).
pub const EXPOSURE_OFFSET: u16 = 4;

/// Minimum vertical blanking lines (Linux v6.12 `IMX219_VBLANK_MIN`).
pub const VBLANK_MIN: u16 = 4;

/// Maximum 16-bit vertical total size (`VTS`) register value (Linux v6.12 `IMX219_VTS_MAX`).
pub const VTS_MAX: u16 = 0xFFFF;

/// Minimum 8-bit analogue gain register value (`0` = 1.0x gain).
pub const ANALOG_GAIN_MIN: u8 = 0;

/// Maximum 8-bit analogue gain register value (`232` = `256 / 24` ≈ 10.67x gain).
pub const ANALOG_GAIN_MAX: u8 = 232;

/// Minimum 16-bit Q8.8 digital gain register value (`0x0100` = 1.0x gain).
pub const DIGITAL_GAIN_MIN: u16 = 0x0100;

/// Maximum 16-bit Q8.8 digital gain register value (`0x0FFF` ≈ 15.996x gain).
pub const DIGITAL_GAIN_MAX: u16 = 0x0FFF;

/// Maximum 10-bit solid-colour test-pattern component value (`0x03FF`).
pub const TEST_PATTERN_COLOR_MAX: u16 = 0x03FF;

/// Minimum settle delay in microseconds after raising `XCLR` before exiting software standby
/// (Linux v6.12 `IMX219_XCLR_MIN_DELAY_US`).
pub const XCLR_MIN_DELAY_US: u32 = 6_200;

/// LP-11 streaming->standby transition delay in microseconds (Linux v6.12 `imx219_probe`).
const LP11_KICK_WAIT_US: u32 = 100;

/// `MODE_SELECT` (`0x0100`) values.
const MODE_STANDBY: u8 = 0x00;
const MODE_STREAMING: u8 = 0x01;

/// `BINNING_MODE_H` / `BINNING_MODE_V` values (Linux v6.12 `drivers/media/i2c/imx219.c`).
const BINNING_NONE: u8 = 0x00;
const BINNING_X2: u8 = 0x01;
const BINNING_X2_ANALOG: u8 = 0x03;

/// Sony IMX219 16-bit register addresses (Linux v6.12 `drivers/media/i2c/imx219.c` and IMX219
/// datasheet).
pub mod reg {
    /// Chip ID high byte (`0x02`).
    pub const CHIP_ID_H: u16 = 0x0000;
    /// Chip ID low byte (`0x19`).
    pub const CHIP_ID_L: u16 = 0x0001;
    /// Software standby / streaming select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// MIPI CSI-2 lane mode (`0x01` = 2-lane, `0x03` = 4-lane).
    pub const CSI_LANE_MODE: u16 = 0x0114;
    /// D-PHY timing control (`0x00` = automatic, `0x01` = manual).
    pub const DPHY_CTRL: u16 = 0x0128;
    /// External clock frequency high byte (Q8.8 MHz: `24 MHz = 0x1800`).
    pub const EXCK_FREQ_H: u16 = 0x012A;
    /// External clock frequency low byte.
    pub const EXCK_FREQ_L: u16 = 0x012B;
    /// Global analogue gain (`0..=232`, `gain = 256 / (256 - reg)`).
    pub const ANALOG_GAIN: u16 = 0x0157;
    /// Global digital gain high byte (Q8.8, `0x0100..=0x0FFF`).
    pub const DIGITAL_GAIN_H: u16 = 0x0158;
    /// Global digital gain low byte.
    pub const DIGITAL_GAIN_L: u16 = 0x0159;
    /// Coarse integration time (exposure in lines) high byte.
    pub const EXPOSURE_H: u16 = 0x015A;
    /// Coarse integration time low byte.
    pub const EXPOSURE_L: u16 = 0x015B;
    /// Frame length lines (`VTS`) high byte.
    pub const VTS_H: u16 = 0x0160;
    /// Frame length lines (`VTS`) low byte.
    pub const VTS_L: u16 = 0x0161;
    /// Line length (`HTS`) high byte.
    pub const LINE_LENGTH_A_H: u16 = 0x0162;
    /// Line length (`HTS`) low byte.
    pub const LINE_LENGTH_A_L: u16 = 0x0163;
    /// Crop X start high byte.
    pub const X_ADD_STA_A_H: u16 = 0x0164;
    /// Crop X end (inclusive) high byte.
    pub const X_ADD_END_A_H: u16 = 0x0166;
    /// Crop Y start high byte.
    pub const Y_ADD_STA_A_H: u16 = 0x0168;
    /// Crop Y end (inclusive) high byte.
    pub const Y_ADD_END_A_H: u16 = 0x016A;
    /// Active output width high byte.
    pub const X_OUTPUT_SIZE_H: u16 = 0x016C;
    /// Active output height high byte.
    pub const Y_OUTPUT_SIZE_H: u16 = 0x016E;
    /// X odd-pixel increment.
    pub const X_ODD_INC_A: u16 = 0x0170;
    /// Y odd-pixel increment.
    pub const Y_ODD_INC_A: u16 = 0x0171;
    /// Image orientation (`bit 0` = horizontal mirror, `bit 1` = vertical flip).
    pub const ORIENTATION: u16 = 0x0172;
    /// Horizontal binning mode (`0x00` = none, `0x01` = x2, `0x03` = x2 analog).
    pub const BINNING_MODE_H: u16 = 0x0174;
    /// Vertical binning mode (`0x00` = none, `0x01` = x2, `0x03` = x2 analog).
    pub const BINNING_MODE_V: u16 = 0x0175;
    /// MIPI CSI-2 data format high byte (`0x0808` = RAW8, `0x0A0A` = RAW10).
    pub const CSI_DATA_FORMAT_A_H: u16 = 0x018C;
    /// MIPI CSI-2 data format low byte.
    pub const CSI_DATA_FORMAT_A_L: u16 = 0x018D;
    /// Video timing pixel clock divider.
    pub const VTPXCK_DIV: u16 = 0x0301;
    /// Video timing system clock divider.
    pub const VTSYCK_DIV: u16 = 0x0303;
    /// Pre-PLL video timing clock divider.
    pub const PREPLLCK_VT_DIV: u16 = 0x0304;
    /// Pre-PLL output clock divider.
    pub const PREPLLCK_OP_DIV: u16 = 0x0305;
    /// Video timing PLL multiplier high byte.
    pub const PLL_VT_MPY_H: u16 = 0x0306;
    /// Video timing PLL multiplier low byte.
    pub const PLL_VT_MPY_L: u16 = 0x0307;
    /// Output pixel clock divider (`8` for RAW8, `10` for RAW10).
    pub const OPPXCK_DIV: u16 = 0x0309;
    /// Output system clock divider.
    pub const OPSYCK_DIV: u16 = 0x030B;
    /// Output PLL multiplier high byte.
    pub const PLL_OP_MPY_H: u16 = 0x030C;
    /// Output PLL multiplier low byte.
    pub const PLL_OP_MPY_L: u16 = 0x030D;
    /// Test pattern selection high byte (16-bit big-endian).
    pub const TEST_PATTERN_H: u16 = 0x0600;
    /// Solid-colour test pattern red channel high byte (10-bit).
    pub const TESTP_RED_H: u16 = 0x0602;
    /// Solid-colour test pattern green-red channel high byte (10-bit).
    pub const TESTP_GREENR_H: u16 = 0x0604;
    /// Solid-colour test pattern blue channel high byte (10-bit).
    pub const TESTP_BLUE_H: u16 = 0x0606;
    /// Solid-colour test pattern green-blue channel high byte (10-bit).
    pub const TESTP_GREENB_H: u16 = 0x0608;
    /// Test pattern window width high byte.
    pub const TP_WINDOW_WIDTH_H: u16 = 0x0624;
    /// Test pattern window height high byte.
    pub const TP_WINDOW_HEIGHT_H: u16 = 0x0626;
}

/// Raw Bayer pixel bit depth on the 2-lane MIPI-CSI bus (native unflipped Bayer order `SRGGB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RawFormat {
    /// 8-bit `SRGGB8` (MIPI CSI-2 data type `0x2A`).
    Raw8,
    /// 10-bit `SRGGB10` packed (MIPI CSI-2 data type `0x2B`).
    Raw10,
}

impl RawFormat {
    /// Bits per pixel (`8` or `10`).
    pub const fn bpp(self) -> u8 {
        match self {
            Self::Raw8 => 8,
            Self::Raw10 => 10,
        }
    }
}

/// Supported 2-lane MIPI-CSI sensor modes (24 MHz `XCLK`, 456 MHz link frequency).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// `640x480` 30 fps, 2x2 binned center crop, 10-bit `SRGGB10`.
    #[default]
    Vga640x480Raw10,
    /// `640x480` 30 fps, 2x2 binned center crop, 8-bit `SRGGB8`.
    Vga640x480Raw8,
    /// `1280x720` 30 fps, 2x2 binned center crop (16:9), 10-bit `SRGGB10`.
    Hd720pRaw10,
    /// `1280x720` 30 fps, 2x2 binned center crop (16:9), 8-bit `SRGGB8`.
    Hd720pRaw8,
    /// `1640x1232` 30 fps, 2x2 binned full-FOV, 10-bit `SRGGB10`.
    Binned1640x1232Raw10,
    /// `1640x1232` 30 fps, 2x2 binned full-FOV, 8-bit `SRGGB8`.
    Binned1640x1232Raw8,
    /// `1920x1080` 30 fps, unbinned center crop (Full HD), 10-bit `SRGGB10`.
    Hd1080pRaw10,
    /// `1920x1080` 30 fps, unbinned center crop (Full HD), 8-bit `SRGGB8`.
    Hd1080pRaw8,
    /// `3280x2464` 15 fps, unbinned full-FOV 8 MP, 10-bit `SRGGB10`.
    Full3280x2464Raw10,
    /// `3280x2464` 15 fps, unbinned full-FOV 8 MP, 8-bit `SRGGB8`.
    Full3280x2464Raw8,
}

/// Geometry and timing metadata for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in pixels.
    pub height: u16,
    /// Nominal frames per second at 24 MHz `XCLK`.
    pub fps: u16,
    /// Raw Bayer pixel depth on the MIPI-CSI link.
    pub format: RawFormat,
    /// Horizontal total size (`LINE_LENGTH_A` / `HTS`) in pixels.
    pub hts: u16,
    /// Default vertical total size (`VTS`) in lines.
    pub vts: u16,
    /// Nominal pixel rate in Hz.
    pub pixel_rate_hz: u32,
}

impl ModeInfo {
    /// Pure-integer conversion from exposure time in microseconds to sensor exposure lines
    /// (rounded to the nearest line, clamped to `EXPOSURE_MIN..=u16::MAX`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        let denom = 1_000_000u64 * self.hts as u64;
        if denom == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
        let lines = div_u64_by_u16(
            div_u64_by_1_000_000(num.saturating_add(denom / 2)),
            self.hts,
        );
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > u16::MAX as u64 {
            u16::MAX
        } else {
            lines as u16
        }
    }

    /// Pure-integer conversion from sensor exposure `lines` to microseconds (rounded to nearest
    /// microsecond, saturating at `u32::MAX`).
    pub const fn lines_to_exposure_us(self, lines: u16) -> u32 {
        let rate = self.pixel_rate_hz as u64;
        if rate == 0 {
            return 0;
        }
        let num = (lines as u64) * (self.hts as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_2LANE_HZ {
            // 182_400_000 = 32 * 3_125 * 1_824 -> exact 32-bit chunking.
            div_u64_by_u16(div_u64_by_u16(rounded >> 5, 3_125), 1_824)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for a
    /// given vertical total size `vts` (returns `0` if `vts == 0` or `hts == 0`).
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

    /// Minimum valid `VTS` for this mode (`height + VBLANK_MIN`).
    pub const fn min_vts(self) -> u16 {
        self.height.saturating_add(VBLANK_MIN)
    }

    /// Maximum achievable frame rate in tenths of a hertz (`Hz * 10`) at [`min_vts`](Self::min_vts).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vts())
    }

    /// Pure-integer `VTS` needed to hit `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`), rounded to
    /// the nearest line and clamped to `[min_vts(), VTS_MAX]`. Returns `None` if `fps_x10 == 0`.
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
        let min = self.min_vts() as u64;
        let max = VTS_MAX as u64;
        if vts < min {
            Some(min as u16)
        } else if vts > max {
            Some(VTS_MAX)
        } else {
            Some(vts as u16)
        }
    }

    /// Pure-integer frame period in microseconds for a given vertical total size `vts`.
    pub const fn frame_period_us(self, vts: u16) -> u32 {
        self.lines_to_exposure_us(vts)
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to `[min_vts(), VTS_MAX]`.
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let lines = self.exposure_us_to_lines(target_period_us);
        let min = self.min_vts();
        if lines < min { min } else { lines }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the IMX219 `VTS - EXPOSURE_OFFSET` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 4, EXPOSURE_MIN)` and
    /// never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_OFFSET);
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
        if lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            lines
        }
    }

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us` and
    /// the hardware `VTS - EXPOSURE_OFFSET` margin.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

const _: () = {
    let hd = Mode::Hd720pRaw8.info();
    let vts_60 = match hd.vts_for_fps_x10(600) {
        Some(v) => v,
        None => 0,
    };
    assert!(vts_60 == 882);
    assert!(hd.frame_rate_hz_x10(vts_60) == 600);
    assert!(hd.max_exposure_us(vts_60, 1_000) <= hd.frame_period_us(vts_60) - 1_000);
    assert!(hd.budget_capped_exposure_lines(vts_60, u32::MAX, 0) <= vts_60 - EXPOSURE_OFFSET);
};

/// Exact `n / 1_000_000` using only 32-bit unsigned divisions (`1_000_000 = 64 * 15_625`),
/// avoiding 64-bit `__udivdi3` runtime helpers on 32-bit MCUs.
const fn div_u64_by_1_000_000(n: u64) -> u64 {
    div_u64_by_u16(n >> 6, 15_625)
}

/// Exact `n / d` for `d != 0` using only 32-bit unsigned divisions (3-step 16-bit chunking),
/// avoiding 64-bit `__udivdi3` runtime helpers on 32-bit MCUs.
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    if n <= u32::MAX as u64 {
        return ((n as u32) / d32) as u64;
    }
    let hi = (n >> 32) as u32;
    let q_hi = hi / d32;
    let r1 = hi % d32;
    let mid = ((n >> 16) as u32) & 0xFFFF;
    let t1 = (r1 << 16) | mid;
    let q_mid = t1 / d32;
    let r2 = t1 % d32;
    let lo = (n as u32) & 0xFFFF;
    let t2 = (r2 << 16) | lo;
    let q_lo = t2 / d32;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// Exact `n / d` (`d != 0`) without calling `__udivdi3` on 32-bit targets.
const fn div_u64_fallback(n: u64, d: u64) -> u64 {
    if n <= u32::MAX as u64 && d <= u32::MAX as u64 {
        return ((n as u32) / (d as u32)) as u64;
    }
    let mut q = 0u64;
    let mut r = 0u64;
    let mut bit = 64u32;
    while bit > 0 {
        bit -= 1;
        r = (r << 1) | ((n >> bit) & 1);
        if r >= d {
            r -= d;
            q |= 1u64 << bit;
        }
    }
    q
}

/// Pure-integer conversion from a Q8.8 fixed-point analogue gain multiplier (`256` = `1.0x`,
/// `512` = `2.0x`, `2048` = `8.0x`) to the IMX219 8-bit register value (`0..=232`, where
/// `gain = 256 / (256 - reg)`). Zero float, pure 32-bit integer arithmetic.
pub const fn analog_gain_q8_to_reg(gain_q8: u16) -> u8 {
    if gain_q8 <= 256 {
        return ANALOG_GAIN_MIN;
    }
    let denom = gain_q8 as u32;
    let rem = (65_536u32 + denom / 2) / denom;
    let reg = 256u32.saturating_sub(rem);
    if reg > ANALOG_GAIN_MAX as u32 {
        ANALOG_GAIN_MAX
    } else {
        reg as u8
    }
}

/// Pure-integer conversion from an IMX219 8-bit analogue gain register value (`0..=232`) back to
/// Q8.8 fixed-point gain (`256` = `1.0x`). Values above `ANALOG_GAIN_MAX` clamp to `232`.
pub const fn analog_gain_reg_to_q8(reg: u8) -> u16 {
    let clamped = if reg > ANALOG_GAIN_MAX {
        ANALOG_GAIN_MAX
    } else {
        reg
    };
    let denom = 256u32 - clamped as u32;
    ((65_536u32 + denom / 2) / denom) as u16
}

/// Clamps a Q8.8 fixed-point digital gain multiplier (`256` = `1.0x`) into the valid IMX219
/// 16-bit register range (`DIGITAL_GAIN_MIN..=DIGITAL_GAIN_MAX`, `0x0100..=0x0FFF`).
pub const fn digital_gain_q8_to_reg(gain_q8: u16) -> u16 {
    if gain_q8 < DIGITAL_GAIN_MIN {
        DIGITAL_GAIN_MIN
    } else if gain_q8 > DIGITAL_GAIN_MAX {
        DIGITAL_GAIN_MAX
    } else {
        gain_q8
    }
}

impl Mode {
    /// Geometry, format, and timing parameters for this mode.
    pub const fn info(self) -> ModeInfo {
        let (width, height, fps, vts, format) = match self {
            Self::Vga640x480Raw10 => (640, 480, 30, 1763, RawFormat::Raw10),
            Self::Vga640x480Raw8 => (640, 480, 30, 1763, RawFormat::Raw8),
            Self::Hd720pRaw10 => (1280, 720, 30, 1763, RawFormat::Raw10),
            Self::Hd720pRaw8 => (1280, 720, 30, 1763, RawFormat::Raw8),
            Self::Binned1640x1232Raw10 => (1640, 1232, 30, 1763, RawFormat::Raw10),
            Self::Binned1640x1232Raw8 => (1640, 1232, 30, 1763, RawFormat::Raw8),
            Self::Hd1080pRaw10 => (1920, 1080, 30, 1763, RawFormat::Raw10),
            Self::Hd1080pRaw8 => (1920, 1080, 30, 1763, RawFormat::Raw8),
            Self::Full3280x2464Raw10 => (3280, 2464, 15, 3526, RawFormat::Raw10),
            Self::Full3280x2464Raw8 => (3280, 2464, 15, 3526, RawFormat::Raw8),
        };
        ModeInfo {
            width,
            height,
            fps,
            format,
            hts: LINE_LENGTH_DEFAULT,
            vts,
            pixel_rate_hz: PIXEL_RATE_2LANE_HZ,
        }
    }

    const fn crop(self) -> modes::CropWindow {
        match self {
            Self::Vga640x480Raw10 | Self::Vga640x480Raw8 => modes::CropWindow {
                x_start: 1000,
                x_end: 2279,
                y_start: 752,
                y_end: 1711,
                binned_2x2: true,
            },
            Self::Hd720pRaw10 | Self::Hd720pRaw8 => modes::CropWindow {
                x_start: 360,
                x_end: 2919,
                y_start: 512,
                y_end: 1951,
                binned_2x2: true,
            },
            Self::Binned1640x1232Raw10 | Self::Binned1640x1232Raw8 => modes::CropWindow {
                x_start: 0,
                x_end: 3279,
                y_start: 0,
                y_end: 2463,
                binned_2x2: true,
            },
            Self::Hd1080pRaw10 | Self::Hd1080pRaw8 => modes::CropWindow {
                x_start: 680,
                x_end: 2599,
                y_start: 692,
                y_end: 1771,
                binned_2x2: false,
            },
            Self::Full3280x2464Raw10 | Self::Full3280x2464Raw8 => modes::CropWindow {
                x_start: 0,
                x_end: 3279,
                y_start: 0,
                y_end: 2463,
                binned_2x2: false,
            },
        }
    }

    const fn binning_reg(self) -> u8 {
        if !self.crop().binned_2x2 {
            BINNING_NONE
        } else {
            match self.info().format {
                RawFormat::Raw8 => BINNING_X2_ANALOG,
                RawFormat::Raw10 => BINNING_X2,
            }
        }
    }
}

/// Built-in test patterns (`TEST_PATTERN`, `0x0600..=0x0601`; Linux v6.12 `imx219.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum TestPattern {
    /// Normal sensor pixels.
    #[default]
    Disabled = 0,
    /// Solid colour controlled by `TESTP_RED` / `GREENR` / `BLUE` / `GREENB`.
    SolidColor = 1,
    /// 100% colour bars.
    ColorBars = 2,
    /// Fade-to-grey colour bars.
    GreyColorBars = 3,
    /// Pseudo-random PN9 sequence.
    Pn9 = 4,
}

/// Configuration for an [`Imx219`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x08..=0x77`, default [`DEFAULT_ADDRESS`] = `0x10`).
    pub address: u8,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new(DEFAULT_ADDRESS)
    }
}

impl SensorConfig {
    /// Default configuration at `address`.
    pub const fn new(address: u8) -> Self {
        Self { address }
    }

    /// Whether the 7-bit I2C address is valid (`0x08..=0x77`).
    pub const fn is_valid(&self) -> bool {
        self.address >= 0x08 && self.address <= 0x77
    }
}

/// Generic Sony IMX219 2-lane MIPI-CSI camera sensor driver over I2C.
#[derive(Debug)]
pub struct Imx219<I> {
    bus: I,
    config: SensorConfig,
    mode: Option<Mode>,
    vts: u16,
    hflip: bool,
    vflip: bool,
}

impl<I> Imx219<I> {
    /// Creates a driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config` has an invalid 7-bit I2C address.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !config.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            config,
            mode: None,
            vts: 0,
            hflip: false,
            vflip: false,
        })
    }

    /// The sensor configuration.
    pub const fn config(&self) -> SensorConfig {
        self.config
    }

    /// The currently programmed [`Mode`], if [`configure_mode`](Self::configure_mode) has run.
    pub const fn mode(&self) -> Option<Mode> {
        self.mode
    }

    /// The currently programmed vertical total size (`VTS`), or `0` before `configure_mode`.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Pure-integer active frame rate in tenths of a hertz (`Hz * 10`), if a mode is configured.
    pub const fn frame_rate_hz_x10(&self) -> Option<u32> {
        match self.mode {
            Some(mode) => Some(mode.info().frame_rate_hz_x10(self.vts)),
            None => None,
        }
    }

    /// Pure-integer active frame period in microseconds, if a mode is configured.
    pub const fn frame_period_us(&self) -> Option<u32> {
        match self.mode {
            Some(mode) => Some(mode.info().frame_period_us(self.vts)),
            None => None,
        }
    }

    /// Maximum safe exposure in microseconds inside the active `vts` frame period minus
    /// `vblank_guard_us`, if a mode is configured.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        match self.mode {
            Some(mode) => Some(mode.info().max_exposure_us(self.vts, vblank_guard_us)),
            None => None,
        }
    }

    fn clamp_exposure_us(&self, exposure_us: u32) -> Result<u16> {
        let mode = self.mode.ok_or(Status::INVALID_ARGUMENT)?;
        let lines = mode.info().exposure_us_to_lines(exposure_us);
        let max_lines = self.vts.saturating_sub(EXPOSURE_OFFSET).max(EXPOSURE_MIN);
        Ok(lines.min(max_lines))
    }

    fn budget_capped_lines(&self, desired_us: u32, vblank_guard_us: u32) -> Result<u16> {
        let mode = self.mode.ok_or(Status::INVALID_ARGUMENT)?;
        Ok(mode
            .info()
            .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us))
    }

    const fn orientation_byte(&self) -> u8 {
        (self.hflip as u8) | ((self.vflip as u8) << 1)
    }

    /// The underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// The underlying I2C bus, mutably.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Gives the I2C bus back.
    pub fn release(self) -> I {
        self.bus
    }
}

impl<I> SensorTimingInfo for Imx219<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        let Some(mode) = self.mode else {
            return SensorClockProfile::ZERO;
        };
        let info = mode.info();
        SensorClockProfile {
            xclk_hz: XCLK_HZ,
            pll_mult: 76,
            pll_prediv: 2,
            pll_sysdiv: 5,
            hts: info.hts,
            vts: self.vts,
            active_height: info.height,
            bpp: info.format.bpp(),
            lanes: 2,
        }
    }
}

impl<I: I2c> Imx219<I> {
    /// Reads the 16-bit chip ID from `CHIP_ID_H` (`0x0000`) and `CHIP_ID_L` (`0x0001`).
    pub fn chip_id(&mut self) -> Result<u16> {
        self.read_reg16(reg::CHIP_ID_H)
    }

    /// Verifies that the device at `config.address` reports [`CHIP_ID`] (`0x0219`) without
    /// modifying any register. Returns `NO_DEVICE` on a mismatched ID.
    pub fn probe(&mut self) -> Result<()> {
        if self.chip_id()? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Probes the sensor, performs the LP-11 standby kick (`streaming -> standby`), loads the
    /// verified 2-lane PLL and common register table, configures crop/binning/RAW8-or-RAW10 output
    /// geometry for `mode`, sets default VTS/exposure/gain, and leaves the sensor in software
    /// standby ready for [`stream_on`](Self::stream_on).
    ///
    /// If `chip_id()` does not equal `0x0219`, returns `NO_DEVICE` without writing any register.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;

        // Power-on LP-11 entry sequence per Linux v6.12 imx219_probe: toggle streaming -> standby
        // briefly so MIPI lanes settle in LP-11 before receiver bring-up.
        self.write_reg8(reg::MODE_SELECT, MODE_STREAMING)?;
        delay.delay_us(LP11_KICK_WAIT_US);
        self.write_reg8(reg::MODE_SELECT, MODE_STANDBY)?;
        delay.delay_us(LP11_KICK_WAIT_US);

        for &(addr, val) in modes::COMMON_REGS_2LANE {
            self.write_reg8(addr, val)?;
        }

        let info = mode.info();
        let crop = mode.crop();
        let bin = mode.binning_reg();
        let bpp = info.format.bpp();

        self.write_reg16(reg::X_ADD_STA_A_H, crop.x_start)?;
        self.write_reg16(reg::X_ADD_END_A_H, crop.x_end)?;
        self.write_reg16(reg::Y_ADD_STA_A_H, crop.y_start)?;
        self.write_reg16(reg::Y_ADD_END_A_H, crop.y_end)?;
        self.write_reg8(reg::BINNING_MODE_H, bin)?;
        self.write_reg8(reg::BINNING_MODE_V, bin)?;
        self.write_reg16(reg::X_OUTPUT_SIZE_H, info.width)?;
        self.write_reg16(reg::Y_OUTPUT_SIZE_H, info.height)?;
        self.write_reg16(reg::TP_WINDOW_WIDTH_H, info.width)?;
        self.write_reg16(reg::TP_WINDOW_HEIGHT_H, info.height)?;
        self.write_reg16(
            reg::CSI_DATA_FORMAT_A_H,
            u16::from(bpp) << 8 | u16::from(bpp),
        )?;
        self.write_reg8(reg::OPPXCK_DIV, bpp)?;

        self.set_vts(info.vts)?;
        let default_exp = info
            .vts
            .saturating_sub(EXPOSURE_OFFSET)
            .clamp(EXPOSURE_MIN, EXPOSURE_DEFAULT);
        self.set_exposure(default_exp)?;
        self.set_analog_gain(ANALOG_GAIN_MIN)?;
        self.set_digital_gain(DIGITAL_GAIN_MIN)?;
        self.write_reg8(reg::ORIENTATION, self.orientation_byte())?;
        self.set_test_pattern(TestPattern::Disabled)?;

        self.mode = Some(mode);
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`MODE_SELECT = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg8(reg::MODE_SELECT, MODE_STREAMING)
    }

    /// Stops MIPI-CSI streaming and enters software standby (`MODE_SELECT = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg8(reg::MODE_SELECT, MODE_STANDBY)
    }

    /// Sets coarse integration time in lines (`EXPOSURE_MIN..=65535`; `0x015A..=0x015B`).
    pub fn set_exposure(&mut self, lines: u16) -> Result<()> {
        if lines < EXPOSURE_MIN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16(reg::EXPOSURE_H, lines)
    }

    /// Sets exposure in microseconds using pure-integer math against the active [`Mode`] timing,
    /// clamped to `EXPOSURE_MIN..=(vts - 4)`. Returns the programmed exposure in lines, or
    /// `INVALID_ARGUMENT` if no mode has been configured yet.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.clamp_exposure_us(exposure_us)?;
        self.set_exposure(lines)?;
        Ok(lines)
    }

    /// Sets exposure in microseconds strictly capped inside the active `vts` frame period minus
    /// `vblank_guard_us` and `EXPOSURE_OFFSET` so auto-exposure never slows down high-FPS modes.
    /// Returns the programmed exposure in whole lines, or `INVALID_ARGUMENT` if no mode is active.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self.budget_capped_lines(desired_us, vblank_guard_us)?;
        self.set_exposure(lines)?;
        Ok(lines)
    }

    /// Sets the 8-bit analogue gain register (`0..=232`; `0x0157`, `gain = 256 / (256 - reg)`).
    pub fn set_analog_gain(&mut self, reg_val: u8) -> Result<()> {
        if reg_val > ANALOG_GAIN_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg8(reg::ANALOG_GAIN, reg_val)
    }

    /// Sets analogue gain from a Q8.8 fixed-point multiplier (`256` = `1.0x`, `512` = `2.0x`),
    /// returning the programmed 8-bit register value (`0..=232`).
    pub fn set_analog_gain_q8(&mut self, gain_q8: u16) -> Result<u8> {
        let reg_val = analog_gain_q8_to_reg(gain_q8);
        self.set_analog_gain(reg_val)?;
        Ok(reg_val)
    }

    /// Sets the 16-bit Q8.8 digital gain register (`0x0100..=0x0FFF`; `0x0158..=0x0159`).
    pub fn set_digital_gain(&mut self, gain_q8: u16) -> Result<()> {
        if !(DIGITAL_GAIN_MIN..=DIGITAL_GAIN_MAX).contains(&gain_q8) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16(reg::DIGITAL_GAIN_H, gain_q8)
    }

    /// Sets vertical total size (`VTS`, `1..=65535`; `0x0160..=0x0161`).
    pub fn set_vts(&mut self, vts: u16) -> Result<()> {
        if vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16(reg::VTS_H, vts)?;
        self.vts = vts;
        Ok(())
    }

    /// Programs `VTS` to match `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`) for the active
    /// [`Mode`], clamped to `[min_vts(), VTS_MAX]`, and returns the achieved frame rate (`Hz * 10`).
    ///
    /// Returns `INVALID_ARGUMENT` if no mode has been configured yet or `fps_x10 == 0`.
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let info = self.mode.ok_or(Status::INVALID_ARGUMENT)?.info();
        let vts = info
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        self.set_vts(vts)?;
        Ok(info.frame_rate_hz_x10(vts))
    }

    /// Sets horizontal mirror (`bit 0`) and vertical flip (`bit 1`) in `ORIENTATION` (`0x0172`).
    /// Note that IMX219 orientation should be updated while in software standby.
    pub fn set_flip(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let byte = (hflip as u8) | ((vflip as u8) << 1);
        self.write_reg8(reg::ORIENTATION, byte)?;
        self.hflip = hflip;
        self.vflip = vflip;
        Ok(())
    }

    /// Enables or disables horizontal mirror in `ORIENTATION` (`0x0172`), preserving `vflip`.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.set_flip(flip, self.vflip)
    }

    /// Enables or disables vertical flip in `ORIENTATION` (`0x0172`), preserving `hflip`.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.set_flip(self.hflip, flip)
    }

    /// Selects a built-in test pattern (`TEST_PATTERN`, `0x0600..=0x0601`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg16(reg::TEST_PATTERN_H, pattern as u16)
    }

    /// Sets the 10-bit solid-colour test pattern RGB components (`0..=0x03FF` each).
    pub fn set_test_pattern_color(
        &mut self,
        red: u16,
        green_r: u16,
        blue: u16,
        green_b: u16,
    ) -> Result<()> {
        if red > TEST_PATTERN_COLOR_MAX
            || green_r > TEST_PATTERN_COLOR_MAX
            || blue > TEST_PATTERN_COLOR_MAX
            || green_b > TEST_PATTERN_COLOR_MAX
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16(reg::TESTP_RED_H, red)?;
        self.write_reg16(reg::TESTP_GREENR_H, green_r)?;
        self.write_reg16(reg::TESTP_BLUE_H, blue)?;
        self.write_reg16(reg::TESTP_GREENB_H, green_b)
    }

    /// Reads one 8-bit register at a 16-bit big-endian address.
    pub fn read_reg8(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .map_err(map_i2c_error)?;
        Ok(out[0])
    }

    /// Writes one 8-bit register at a 16-bit big-endian address.
    pub fn write_reg8(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .map_err(map_i2c_error)
    }

    /// Reads a 16-bit big-endian register pair starting at `register`.
    pub fn read_reg16(&mut self, register: u16) -> Result<u16> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 2];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .map_err(map_i2c_error)?;
        Ok(u16::from_be_bytes(out))
    }

    /// Writes a 16-bit big-endian register pair starting at `register`.
    pub fn write_reg16(&mut self, register: u16, value: u16) -> Result<()> {
        let [ahi, alo] = register.to_be_bytes();
        let [vhi, vlo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[ahi, alo, vhi, vlo])
            .map_err(map_i2c_error)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx219<I> {
    /// Async counterpart to [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        self.read_reg16_async(reg::CHIP_ID_H).await
    }

    /// Async counterpart to [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.chip_id_async().await? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async counterpart to [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;

        self.write_reg8_async(reg::MODE_SELECT, MODE_STREAMING)
            .await?;
        delay.delay_us(LP11_KICK_WAIT_US).await;
        self.write_reg8_async(reg::MODE_SELECT, MODE_STANDBY)
            .await?;
        delay.delay_us(LP11_KICK_WAIT_US).await;

        for &(addr, val) in modes::COMMON_REGS_2LANE {
            self.write_reg8_async(addr, val).await?;
        }

        let info = mode.info();
        let crop = mode.crop();
        let bin = mode.binning_reg();
        let bpp = info.format.bpp();

        self.write_reg16_async(reg::X_ADD_STA_A_H, crop.x_start)
            .await?;
        self.write_reg16_async(reg::X_ADD_END_A_H, crop.x_end)
            .await?;
        self.write_reg16_async(reg::Y_ADD_STA_A_H, crop.y_start)
            .await?;
        self.write_reg16_async(reg::Y_ADD_END_A_H, crop.y_end)
            .await?;
        self.write_reg8_async(reg::BINNING_MODE_H, bin).await?;
        self.write_reg8_async(reg::BINNING_MODE_V, bin).await?;
        self.write_reg16_async(reg::X_OUTPUT_SIZE_H, info.width)
            .await?;
        self.write_reg16_async(reg::Y_OUTPUT_SIZE_H, info.height)
            .await?;
        self.write_reg16_async(reg::TP_WINDOW_WIDTH_H, info.width)
            .await?;
        self.write_reg16_async(reg::TP_WINDOW_HEIGHT_H, info.height)
            .await?;
        self.write_reg16_async(
            reg::CSI_DATA_FORMAT_A_H,
            u16::from(bpp) << 8 | u16::from(bpp),
        )
        .await?;
        self.write_reg8_async(reg::OPPXCK_DIV, bpp).await?;

        self.set_vts_async(info.vts).await?;
        let default_exp = info
            .vts
            .saturating_sub(EXPOSURE_OFFSET)
            .clamp(EXPOSURE_MIN, EXPOSURE_DEFAULT);
        self.set_exposure_async(default_exp).await?;
        self.set_analog_gain_async(ANALOG_GAIN_MIN).await?;
        self.set_digital_gain_async(DIGITAL_GAIN_MIN).await?;
        self.write_reg8_async(reg::ORIENTATION, self.orientation_byte())
            .await?;
        self.set_test_pattern_async(TestPattern::Disabled).await?;

        self.mode = Some(mode);
        Ok(())
    }

    /// Async counterpart to [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg8_async(reg::MODE_SELECT, MODE_STREAMING)
            .await
    }

    /// Async counterpart to [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg8_async(reg::MODE_SELECT, MODE_STANDBY).await
    }

    /// Async counterpart to [`set_exposure`](Self::set_exposure).
    pub async fn set_exposure_async(&mut self, lines: u16) -> Result<()> {
        if lines < EXPOSURE_MIN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16_async(reg::EXPOSURE_H, lines).await
    }

    /// Async counterpart to [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.clamp_exposure_us(exposure_us)?;
        self.set_exposure_async(lines).await?;
        Ok(lines)
    }

    /// Async counterpart to [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self.budget_capped_lines(desired_us, vblank_guard_us)?;
        self.set_exposure_async(lines).await?;
        Ok(lines)
    }

    /// Async counterpart to [`set_analog_gain`](Self::set_analog_gain).
    pub async fn set_analog_gain_async(&mut self, reg_val: u8) -> Result<()> {
        if reg_val > ANALOG_GAIN_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg8_async(reg::ANALOG_GAIN, reg_val).await
    }

    /// Async counterpart to [`set_analog_gain_q8`](Self::set_analog_gain_q8).
    pub async fn set_analog_gain_q8_async(&mut self, gain_q8: u16) -> Result<u8> {
        let reg_val = analog_gain_q8_to_reg(gain_q8);
        self.set_analog_gain_async(reg_val).await?;
        Ok(reg_val)
    }

    /// Async counterpart to [`set_digital_gain`](Self::set_digital_gain).
    pub async fn set_digital_gain_async(&mut self, gain_q8: u16) -> Result<()> {
        if !(DIGITAL_GAIN_MIN..=DIGITAL_GAIN_MAX).contains(&gain_q8) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16_async(reg::DIGITAL_GAIN_H, gain_q8).await
    }

    /// Async counterpart to [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<()> {
        if vts == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16_async(reg::VTS_H, vts).await?;
        self.vts = vts;
        Ok(())
    }

    /// Async counterpart to [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let info = self.mode.ok_or(Status::INVALID_ARGUMENT)?.info();
        let vts = info
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        self.set_vts_async(vts).await?;
        Ok(info.frame_rate_hz_x10(vts))
    }

    /// Async counterpart to [`set_flip`](Self::set_flip).
    pub async fn set_flip_async(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let byte = (hflip as u8) | ((vflip as u8) << 1);
        self.write_reg8_async(reg::ORIENTATION, byte).await?;
        self.hflip = hflip;
        self.vflip = vflip;
        Ok(())
    }

    /// Async counterpart to [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flip_async(flip, self.vflip).await
    }

    /// Async counterpart to [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flip_async(self.hflip, flip).await
    }

    /// Async counterpart to [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg16_async(reg::TEST_PATTERN_H, pattern as u16)
            .await
    }

    /// Async counterpart to [`set_test_pattern_color`](Self::set_test_pattern_color).
    pub async fn set_test_pattern_color_async(
        &mut self,
        red: u16,
        green_r: u16,
        blue: u16,
        green_b: u16,
    ) -> Result<()> {
        if red > TEST_PATTERN_COLOR_MAX
            || green_r > TEST_PATTERN_COLOR_MAX
            || blue > TEST_PATTERN_COLOR_MAX
            || green_b > TEST_PATTERN_COLOR_MAX
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg16_async(reg::TESTP_RED_H, red).await?;
        self.write_reg16_async(reg::TESTP_GREENR_H, green_r).await?;
        self.write_reg16_async(reg::TESTP_BLUE_H, blue).await?;
        self.write_reg16_async(reg::TESTP_GREENB_H, green_b).await
    }

    /// Async counterpart to [`read_reg8`](Self::read_reg8).
    pub async fn read_reg8_async(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .await
            .map_err(map_i2c_error)?;
        Ok(out[0])
    }

    /// Async counterpart to [`write_reg8`](Self::write_reg8).
    pub async fn write_reg8_async(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .await
            .map_err(map_i2c_error)
    }

    /// Async counterpart to [`read_reg16`](Self::read_reg16).
    pub async fn read_reg16_async(&mut self, register: u16) -> Result<u16> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 2];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .await
            .map_err(map_i2c_error)?;
        Ok(u16::from_be_bytes(out))
    }

    /// Async counterpart to [`write_reg16`](Self::write_reg16).
    pub async fn write_reg16_async(&mut self, register: u16, value: u16) -> Result<()> {
        let [ahi, alo] = register.to_be_bytes();
        let [vhi, vlo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[ahi, alo, vhi, vlo])
            .await
            .map_err(map_i2c_error)
    }
}

fn map_i2c_error<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

impl<I: I2c> CameraControl for Imx219<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx219::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx219::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx219::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx219::set_analog_gain_q8(self, gain_q8).map(u16::from)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx219::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx219::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx219::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Imx219<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Imx219::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Imx219::max_exposure_us(self, vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Imx219::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Imx219<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        match self.mode {
            Some(mode) => (mode.info().min_vts(), VTS_MAX),
            None => (0, 0),
        }
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Imx219::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode {
            Some(mode) => mode.info().vts_for_target_period_us(target_period_us),
            None => 0,
        }
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let Some(mode) = self.mode else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let clamped = vts.clamp(mode.info().min_vts(), VTS_MAX);
        Imx219::set_vts(self, clamped)?;
        Ok(clamped)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx219<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx219::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx219::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx219::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx219::set_analog_gain_q8_async(self, gain_q8)
            .await
            .map(u16::from)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx219::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx219::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx219::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Imx219<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Imx219::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Imx219::max_exposure_us(self, vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Imx219::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Imx219<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        match self.mode {
            Some(mode) => (mode.info().min_vts(), VTS_MAX),
            None => (0, 0),
        }
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Imx219::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode {
            Some(mode) => mode.info().vts_for_target_period_us(target_period_us),
            None => 0,
        }
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let Some(mode) = self.mode else {
            return Err(Status::INVALID_ARGUMENT);
        };
        let clamped = vts.clamp(mode.info().min_vts(), VTS_MAX);
        Imx219::set_vts_async(self, clamped).await?;
        Ok(clamped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_info_and_fps_math_match_2lane_24mhz_timing() {
        for (mode, exp_fps_x10) in [
            (Mode::Vga640x480Raw10, 300),
            (Mode::Vga640x480Raw8, 300),
            (Mode::Hd720pRaw10, 300),
            (Mode::Hd720pRaw8, 300),
            (Mode::Binned1640x1232Raw10, 300),
            (Mode::Binned1640x1232Raw8, 300),
            (Mode::Hd1080pRaw10, 300),
            (Mode::Hd1080pRaw8, 300),
            (Mode::Full3280x2464Raw10, 150),
            (Mode::Full3280x2464Raw8, 150),
        ] {
            let info = mode.info();
            assert_eq!(info.frame_rate_hz_x10(info.vts), exp_fps_x10);
            let computed_vts = info.vts_for_fps_x10(exp_fps_x10).unwrap();
            assert!((i32::from(computed_vts) - i32::from(info.vts)).abs() <= 1);
            assert_eq!(info.frame_rate_hz_x10(computed_vts), exp_fps_x10);
            assert!(info.max_fps_x10() >= exp_fps_x10);
            assert_eq!(info.vts_for_fps_x10(0), None);
        }

        // Dynamic FPS tuning on 720p: 60.0 fps -> VTS = 882 (rounded nearest).
        let hd720 = Mode::Hd720pRaw8.info();
        let vts_60 = hd720.vts_for_fps_x10(600).unwrap();
        assert_eq!(vts_60, 882);
        assert_eq!(hd720.frame_rate_hz_x10(vts_60), 600);
        // Unreachable FPS clamps to min_vts (720 + 4 = 724).
        assert_eq!(hd720.vts_for_fps_x10(2000), Some(724));
    }

    #[test]
    fn exposure_and_gain_integer_conversions_round_trip() {
        let info = Mode::Hd1080pRaw10.info();
        // 10 ms at 182.4 MHz / 3448 px/line = 529.0 lines.
        let lines = info.exposure_us_to_lines(10_000);
        assert_eq!(lines, 529);
        assert!((info.lines_to_exposure_us(lines) as i32 - 10_000).abs() <= 20);
        assert_eq!(info.exposure_us_to_lines(0), EXPOSURE_MIN);

        // IMX219 analogue gain curve: gain = 256 / (256 - reg).
        assert_eq!(analog_gain_q8_to_reg(0), 0);
        assert_eq!(analog_gain_q8_to_reg(256), 0);
        assert_eq!(analog_gain_q8_to_reg(512), 128);
        assert_eq!(analog_gain_q8_to_reg(1024), 192);
        assert_eq!(analog_gain_q8_to_reg(2048), 224);
        assert_eq!(analog_gain_q8_to_reg(u16::MAX), ANALOG_GAIN_MAX);

        assert_eq!(analog_gain_reg_to_q8(0), 256);
        assert_eq!(analog_gain_reg_to_q8(128), 512);
        assert_eq!(analog_gain_reg_to_q8(192), 1024);
        assert_eq!(analog_gain_reg_to_q8(224), 2048);
        assert_eq!(analog_gain_reg_to_q8(232), 2731);
        assert_eq!(analog_gain_reg_to_q8(255), 2731);

        // Digital gain Q8.8 clamp.
        assert_eq!(digital_gain_q8_to_reg(0), DIGITAL_GAIN_MIN);
        assert_eq!(digital_gain_q8_to_reg(512), 512);
        assert_eq!(digital_gain_q8_to_reg(u16::MAX), DIGITAL_GAIN_MAX);
    }

    #[test]
    fn crop_windows_preserve_even_bayer_phase_and_symmetry() {
        for mode in [
            Mode::Vga640x480Raw10,
            Mode::Vga640x480Raw8,
            Mode::Hd720pRaw10,
            Mode::Hd720pRaw8,
            Mode::Binned1640x1232Raw10,
            Mode::Binned1640x1232Raw8,
            Mode::Hd1080pRaw10,
            Mode::Hd1080pRaw8,
            Mode::Full3280x2464Raw10,
            Mode::Full3280x2464Raw8,
        ] {
            let info = mode.info();
            let crop = mode.crop();
            let factor = if crop.binned_2x2 { 2 } else { 1 };
            assert_eq!(crop.x_start % 2, 0);
            assert_eq!(crop.y_start % 2, 0);
            assert_eq!(crop.x_end - crop.x_start + 1, info.width * factor);
            assert_eq!(crop.y_end - crop.y_start + 1, info.height * factor);
        }
    }
}
