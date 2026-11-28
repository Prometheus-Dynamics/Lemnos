//! Generic, board-agnostic OmniVision OV5647 5 MP 2-lane MIPI-CSI camera sensor driver over I2C
//! (SCCB, 16-bit big-endian register addresses).
//!
//! Status: verified on hardware (OV5647 silicon at I2C `0x36`: chip ID `0x5647`,
//! `Vga640x480Raw8`, `PLL_CTRL0 = 0x18`, `VTS = 0x01F8`, test-pattern toggle, `stream_on` /
//! `stream_off`).
//!
//! The driver speaks only to the sensor's I2C registers. Power rails, input clock (`XVCLK`), reset
//! and power-down pins, and MIPI-CSI receiver setup belong to the board crate.
//!
//! Register addresses, chip ID (`0x5647`), 2-lane MIPI-CSI mode tables (`640x480` 60 fps,
//! `1280x720` 60 fps, `1280x960` 30 fps, `1296x972` 30 fps 2x2 binned, `1920x1080` 30 fps
//! center-cropped, and `2592x1944` 15 fps full resolution), PLL descriptors (`0x3034..=0x303C`,
//! `0x3106`), exposure/gain encodings, `MIPI_CTRL00` LP-11 stream gating and test-pattern codes
//! follow the OmniVision OV5647 datasheet and upstream Linux kernel v6.12
//! (`drivers/media/i2c/ov5647.c`).

#![no_std]
#![forbid(unsafe_code)]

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

/// Default 7-bit I2C / SCCB address of the OV5647.
pub const DEFAULT_ADDRESS: u8 = 0x36;

/// Expected 16-bit chip ID read from `CHIP_ID_H` (`0x300A`) and `CHIP_ID_L` (`0x300B`).
pub const CHIP_ID: u16 = 0x5647;

/// Minimum exposure in lines per Linux `drivers/media/i2c/ov5647.c`.
pub const EXPOSURE_MIN: u16 = 4;
/// Minimum vertical blanking lines per Linux v6.12 `drivers/media/i2c/ov5647.c`
/// (`OV5647_VBLANK_MIN`).
pub const VBLANK_MIN: u16 = 4;
/// Maximum 10-bit analogue gain register value (`16` = 1x gain).
pub const GAIN_MAX: u16 = 0x03FF;
/// Maximum 15-bit vertical total size (`VTS`) register value.
pub const VTS_MAX: u16 = 0x7FFF;

/// Verified `VTS` preset for `Mode::Hd720pRaw8` / `Mode::Hd720pRaw10` at `40.0 Hz`
/// (`81.6667 MHz`, `HTS = 1800`, `VTS = 1134 = 0x046E`, `vblank = 414` lines).
pub const VTS_720P_40HZ: u16 = 1_134;
/// Verified `VTS` preset for `Mode::Hd720pRaw8` / `Mode::Hd720pRaw10` at `45.0 Hz`
/// (`81.6667 MHz`, `HTS = 1800`, `VTS = 1008 = 0x03F0`, `vblank = 288` lines).
pub const VTS_720P_45HZ: u16 = 1_008;
/// Verified `VTS` preset for `Mode::Hd720pRaw8` / `Mode::Hd720pRaw10` at `50.0 Hz`
/// (`81.6667 MHz`, `HTS = 1800`, `VTS = 907 = 0x038B`, `vblank = 187` lines).
pub const VTS_720P_50HZ: u16 = 907;
/// Verified `VTS` preset for `Mode::Hd720pRaw8` / `Mode::Hd720pRaw10` at `60.0 Hz`
/// (`81.6667 MHz`, `HTS = 1800`, `VTS = 756 = 0x02F4`, `vblank = 36` lines).
pub const VTS_720P_60HZ: u16 = 756;

const _: () = {
    let hd = Mode::Hd720pRaw8.info();
    assert!(matches!(hd.vts_for_fps_x10(400), Some(VTS_720P_40HZ)));
    assert!(matches!(hd.vts_for_fps_x10(450), Some(VTS_720P_45HZ)));
    assert!(matches!(hd.vts_for_fps_x10(500), Some(VTS_720P_50HZ)));
    assert!(matches!(hd.vts_for_fps_x10(600), Some(VTS_720P_60HZ)));
    assert!(hd.frame_rate_hz_x10(VTS_720P_40HZ) == 400);
    assert!(hd.frame_rate_hz_x10(VTS_720P_45HZ) == 450);
    assert!(hd.frame_rate_hz_x10(VTS_720P_50HZ) == 500);
    assert!(hd.frame_rate_hz_x10(VTS_720P_60HZ) == 600);
};

/// Software reset settle time in milliseconds.
const SW_RESET_WAIT_MS: u32 = 5;

/// `SC_CMMN_PLL_CTRL0` (`0x3034`) MIPI bit-mode values (OV5647 datasheet).
const PLL_CTRL0_RAW8: u8 = 0x18;
const PLL_CTRL0_RAW10: u8 = 0x1A;

/// `MIPI_CTRL00` (`0x4800`) flags (Linux v6.12 `drivers/media/i2c/ov5647.c`).
const MIPI_CTRL00_CLOCK_LANE_GATE: u8 = 1 << 5;
const MIPI_CTRL00_LINE_SYNC_ENABLE: u8 = 1 << 4;
const MIPI_CTRL00_BUS_IDLE: u8 = 1 << 2;
const MIPI_CTRL00_CLOCK_LANE_DISABLE: u8 = 1 << 0;

/// Combined sensor + ISP flip bits (`[2:1]`) in `TIMING_TC_REG20` (`0x3820`) and
/// `TIMING_TC_REG21` (`0x3821`).
const FLIP_MASK: u8 = 0x06;

/// `AEC_AGC` (`0x3503`) manual control bits.
const AEC_MANUAL_BIT: u8 = 1 << 0;
const AGC_MANUAL_BIT: u8 = 1 << 1;

/// OmniVision OV5647 16-bit register addresses (Linux v6.12 `drivers/media/i2c/ov5647.c` and
/// OV5647 datasheet).
pub mod reg {
    /// Software standby (`0x00` = standby, `0x01` = active).
    pub const SW_STANDBY: u16 = 0x0100;
    /// Software reset (`0x01` = reset).
    pub const SW_RESET: u16 = 0x0103;
    /// Chip ID high byte (`0x56`).
    pub const CHIP_ID_H: u16 = 0x300A;
    /// Chip ID low byte (`0x47`).
    pub const CHIP_ID_L: u16 = 0x300B;
    /// Pad output enable (`0x00` = MIPI active, `0x01` = disabled).
    pub const PAD_OUT: u16 = 0x300D;
    /// PLL control 0 (`0x18` = RAW8, `0x1A` = RAW10).
    pub const PLL_CTRL0: u16 = 0x3034;
    /// Exposure bits `[19:16]` (lines `[15:12]`).
    pub const EXP_HI: u16 = 0x3500;
    /// Exposure bits `[15:8]` (lines `[11:4]`).
    pub const EXP_MID: u16 = 0x3501;
    /// Exposure bits `[7:0]` (lines `[3:0] << 4`).
    pub const EXP_LO: u16 = 0x3502;
    /// Manual AEC (bit 0) / AGC (bit 1) control.
    pub const AEC_AGC: u16 = 0x3503;
    /// Analogue gain high byte (bits `[1:0]`).
    pub const GAIN_HI: u16 = 0x350A;
    /// Analogue gain low byte.
    pub const GAIN_LO: u16 = 0x350B;
    /// Vertical total size high byte.
    pub const VTS_HI: u16 = 0x380E;
    /// Vertical total size low byte.
    pub const VTS_LO: u16 = 0x380F;
    /// Timing control 20 (vertical flip + vertical binning).
    pub const TIMING_TC_REG20: u16 = 0x3820;
    /// Timing control 21 (horizontal mirror + horizontal binning).
    pub const TIMING_TC_REG21: u16 = 0x3821;
    /// Frame-off control (`0x00` = stream, `0x0F` = halt output).
    pub const FRAME_OFF_NUMBER: u16 = 0x4202;
    /// MIPI control 00 (LP-11 bus idle, clock lane gate/disable).
    pub const MIPI_CTRL00: u16 = 0x4800;
    /// MIPI control 14 (virtual channel in bits `[7:6]`).
    pub const MIPI_CTRL14: u16 = 0x4814;
    /// ISP control 3D (test pattern selection).
    pub const ISP_CTRL3D: u16 = 0x503D;
}

/// Raw Bayer pixel bit depth on the 2-lane MIPI-CSI bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RawFormat {
    /// 8-bit `SBGGR8` (MIPI CSI-2 data type `0x2A`).
    Raw8,
    /// 10-bit `SBGGR10` packed (MIPI CSI-2 data type `0x2B`).
    Raw10,
}

/// Supported 2-lane MIPI-CSI sensor modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// `640x480` 60 fps, 2x2 binned + subsampled full-FOV, 10-bit `SBGGR10`.
    #[default]
    Vga640x480Raw10,
    /// `640x480` 60 fps, 2x2 binned + subsampled full-FOV, 8-bit `SBGGR8`.
    Vga640x480Raw8,
    /// `1280x720` 60 fps, 2x2 binned 16:9 HD crop, 10-bit `SBGGR10`.
    Hd720pRaw10,
    /// `1280x720` 60 fps, 2x2 binned 16:9 HD crop, 8-bit `SBGGR8`.
    Hd720pRaw8,
    /// `1280x960` 30 fps, 2x2 binned centered 4:3 full-FOV crop, 10-bit `SBGGR10`.
    Binned1280x960Raw10,
    /// `1280x960` 30 fps, 2x2 binned centered 4:3 full-FOV crop, 8-bit `SBGGR8`.
    Binned1280x960Raw8,
    /// `1296x972` 30 fps, 2x2 binned full-FOV, 10-bit `SBGGR10`.
    Binned1296x972Raw10,
    /// `1296x972` 30 fps, 2x2 binned full-FOV, 8-bit `SBGGR8`.
    Binned1296x972Raw8,
    /// `1920x1080` 30 fps, center-cropped Full HD, 10-bit `SBGGR10`.
    Hd1080pRaw10,
    /// `1920x1080` 30 fps, center-cropped Full HD, 8-bit `SBGGR8`.
    Hd1080pRaw8,
    /// `2592x1944` 15 fps, full-resolution full-FOV 5 MP, 10-bit `SBGGR10`.
    Full2592x1944Raw10,
    /// `2592x1944` 15 fps, full-resolution full-FOV 5 MP, 8-bit `SBGGR8`.
    Full2592x1944Raw8,
}

/// Geometry and timing metadata for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in pixels.
    pub height: u16,
    /// Nominal frames per second at 25 MHz `XVCLK`.
    pub fps: u16,
    /// Raw Bayer pixel depth on the MIPI-CSI link.
    pub format: RawFormat,
    /// Horizontal total size (`HTS`) in pixels.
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
        let us = div_u64_fallback(num.saturating_add(rate / 2), rate);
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

    /// Minimum valid `VTS` for this mode (`height + VBLANK_MIN`, per Linux v6.12
    /// `OV5647_VBLANK_MIN = 4`).
    pub const fn min_vts(self) -> u16 {
        let min = self.height.saturating_add(VBLANK_MIN);
        if min > VTS_MAX { VTS_MAX } else { min }
    }

    /// Vertical blanking lines (`vts - height`, saturating at `0`) for a given `vts`.
    pub const fn vblank_for_vts(self, vts: u16) -> u16 {
        vts.saturating_sub(self.height)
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
        if lines < min {
            min
        } else if lines > VTS_MAX {
            VTS_MAX
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the OV5647 `VTS - 4` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 4, EXPOSURE_MIN)` and
    /// never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(VBLANK_MIN);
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
        // Step down at most once if rounding pushed the line duration above `budget_us`.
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
    /// the hardware `VTS - 4` margin.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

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

/// PLL register descriptor for one OV5647 mode at `25 MHz` `XVCLK` (OV5647 datasheet Section 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PllConfig {
    /// Nominal external `XVCLK` reference clock in Hz (`25_000_000`).
    pub input_clk_hz: u32,
    /// `SC_CMMN_PLL_CTRL0` (`0x3034`: `0x18` RAW8, `0x1A` RAW10).
    pub pll_ctrl0: u8,
    /// `SC_CMMN_PLL_CTRL1` (`0x3035`: system/MIPI divider).
    pub pll_ctrl1: u8,
    /// `SC_CMMN_PLL_CTRL2` (`0x3036`: PLL multiplier).
    pub pll_ctrl2: u8,
    /// `SC_CMMN_PLL_CTRL3` (`0x303C`: PLL root/pre-divider).
    pub pll_ctrl3: u8,
    /// `SYSCLK_DIV` (`0x3106`: system clock divider).
    pub sysclk_div: u8,
    /// Active MIPI CSI-2 data lanes (`2`).
    pub mipi_lanes: u8,
}

/// Converts a Q8.8 fixed-point gain (`256` = `1.0x`, `512` = `2.0x`) to the OV5647's 10-bit Q4.4
/// analogue gain register value (`16` = `1.0x`, clamped to `0..=GAIN_MAX`).
pub const fn gain_q8_to_reg(gain_q8: u16) -> u16 {
    let reg = (gain_q8 as u32 + 8) >> 4;
    if reg > GAIN_MAX as u32 {
        GAIN_MAX
    } else {
        reg as u16
    }
}

/// Converts a 10-bit Q4.4 analogue gain register value (`16` = `1.0x`, `0..=GAIN_MAX`) back into
/// Q8.8 fixed-point gain (`256` = `1.0x`).
pub const fn gain_reg_to_q8(gain_reg: u16) -> u16 {
    let clamped = if gain_reg > GAIN_MAX {
        GAIN_MAX
    } else {
        gain_reg
    };
    clamped << 4
}

impl Mode {
    /// PLL register configuration for this mode at `25 MHz` `XVCLK`.
    pub const fn pll_config(self) -> PllConfig {
        let pll_ctrl0 = match self.info().format {
            RawFormat::Raw8 => PLL_CTRL0_RAW8,
            RawFormat::Raw10 => PLL_CTRL0_RAW10,
        };
        let pll_ctrl2 = match self {
            Self::Vga640x480Raw10 | Self::Vga640x480Raw8 => 0x46,
            Self::Hd720pRaw10
            | Self::Hd720pRaw8
            | Self::Binned1280x960Raw10
            | Self::Binned1280x960Raw8
            | Self::Binned1296x972Raw10
            | Self::Binned1296x972Raw8
            | Self::Hd1080pRaw10
            | Self::Hd1080pRaw8 => 0x62,
            Self::Full2592x1944Raw10 | Self::Full2592x1944Raw8 => 0x69,
        };
        PllConfig {
            input_clk_hz: 25_000_000,
            pll_ctrl0,
            pll_ctrl1: 0x21,
            pll_ctrl2,
            pll_ctrl3: 0x11,
            sysclk_div: 0xF5,
            mipi_lanes: 2,
        }
    }

    /// Geometry, format and timing parameters for this mode.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Vga640x480Raw10 => ModeInfo {
                width: 640,
                height: 480,
                fps: 60,
                format: RawFormat::Raw10,
                hts: 1852,
                vts: 0x01F8,
                pixel_rate_hz: 55_000_000,
            },
            Self::Vga640x480Raw8 => ModeInfo {
                width: 640,
                height: 480,
                fps: 60,
                format: RawFormat::Raw8,
                hts: 1852,
                vts: 0x01F8,
                pixel_rate_hz: 55_000_000,
            },
            Self::Hd720pRaw10 => ModeInfo {
                width: 1280,
                height: 720,
                fps: 60,
                format: RawFormat::Raw10,
                hts: 1800,
                vts: 0x02F4,
                pixel_rate_hz: 81_666_700,
            },
            Self::Hd720pRaw8 => ModeInfo {
                width: 1280,
                height: 720,
                fps: 60,
                format: RawFormat::Raw8,
                hts: 1800,
                vts: 0x02F4,
                pixel_rate_hz: 81_666_700,
            },
            Self::Binned1280x960Raw10 => ModeInfo {
                width: 1280,
                height: 960,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 1896,
                vts: 0x059B,
                pixel_rate_hz: 81_666_700,
            },
            Self::Binned1280x960Raw8 => ModeInfo {
                width: 1280,
                height: 960,
                fps: 30,
                format: RawFormat::Raw8,
                hts: 1896,
                vts: 0x059B,
                pixel_rate_hz: 81_666_700,
            },
            Self::Binned1296x972Raw10 => ModeInfo {
                width: 1296,
                height: 972,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 1896,
                vts: 0x059B,
                pixel_rate_hz: 81_666_700,
            },
            Self::Binned1296x972Raw8 => ModeInfo {
                width: 1296,
                height: 972,
                fps: 30,
                format: RawFormat::Raw8,
                hts: 1896,
                vts: 0x059B,
                pixel_rate_hz: 81_666_700,
            },
            Self::Hd1080pRaw10 => ModeInfo {
                width: 1920,
                height: 1080,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 2416,
                vts: 0x0450,
                pixel_rate_hz: 81_666_700,
            },
            Self::Hd1080pRaw8 => ModeInfo {
                width: 1920,
                height: 1080,
                fps: 30,
                format: RawFormat::Raw8,
                hts: 2416,
                vts: 0x0450,
                pixel_rate_hz: 81_666_700,
            },
            Self::Full2592x1944Raw10 => ModeInfo {
                width: 2592,
                height: 1944,
                fps: 15,
                format: RawFormat::Raw10,
                hts: 2844,
                vts: 0x07B0,
                pixel_rate_hz: 87_500_000,
            },
            Self::Full2592x1944Raw8 => ModeInfo {
                width: 2592,
                height: 1944,
                fps: 15,
                format: RawFormat::Raw8,
                hts: 2844,
                vts: 0x07B0,
                pixel_rate_hz: 87_500_000,
            },
        }
    }

    const fn reg_table(self) -> &'static [modes::RegVal] {
        match self {
            Self::Vga640x480Raw10 | Self::Vga640x480Raw8 => modes::VGA_640X480_10BPP,
            Self::Hd720pRaw10
            | Self::Hd720pRaw8
            | Self::Binned1280x960Raw10
            | Self::Binned1280x960Raw8
            | Self::Binned1296x972Raw10
            | Self::Binned1296x972Raw8 => modes::BINNED_1296X972_10BPP,
            Self::Hd1080pRaw10 | Self::Hd1080pRaw8 => modes::HD_1920X1080_10BPP,
            Self::Full2592x1944Raw10 | Self::Full2592x1944Raw8 => modes::FULL_2592X1944_10BPP,
        }
    }

    const fn window_overrides(self) -> &'static [modes::RegVal] {
        match self {
            Self::Binned1280x960Raw10 | Self::Binned1280x960Raw8 => modes::WINDOW_1280X960_OVERRIDE,
            Self::Hd720pRaw10 | Self::Hd720pRaw8 => modes::WINDOW_1280X720_60FPS_OVERRIDE,
            _ => &[],
        }
    }
}

/// Built-in ISP test patterns (`ISP_CTRL3D`, `0x503D`; Linux v6.12 `ov5647_test_pattern_val`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TestPattern {
    /// Normal sensor pixels.
    #[default]
    Disabled = 0x00,
    /// Vertical colour bars.
    ColorBars = 0x80,
    /// Pseudo-random data.
    RandomData = 0x81,
    /// Colour squares.
    ColorSquares = 0x82,
}

/// Configuration for an [`Ov5647`] instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x08..=0x77`, default [`DEFAULT_ADDRESS`] = `0x36`).
    pub address: u8,
    /// Whether to gate the MIPI clock lane between lines (`MIPI_CTRL00` bits 5 and 4).
    /// `false` selects continuous clock mode.
    pub non_continuous_clock: bool,
    /// MIPI CSI-2 virtual channel (`0..=3`, default `0`).
    pub virtual_channel: u8,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new(DEFAULT_ADDRESS)
    }
}

impl SensorConfig {
    /// Default configuration at `address`: continuous MIPI clock, virtual channel 0.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            non_continuous_clock: false,
            virtual_channel: 0,
        }
    }

    /// Selects non-continuous (`true`) or continuous (`false`) MIPI clock lane mode.
    pub const fn with_non_continuous_clock(mut self, enabled: bool) -> Self {
        self.non_continuous_clock = enabled;
        self
    }

    /// Sets the MIPI CSI-2 virtual channel (`0..=3`).
    pub const fn with_virtual_channel(mut self, channel: u8) -> Self {
        self.virtual_channel = channel;
        self
    }

    /// Whether the address (`0x08..=0x77`) and virtual channel (`0..=3`) are valid.
    pub const fn is_valid(&self) -> bool {
        self.address >= 0x08 && self.address <= 0x77 && self.virtual_channel <= 3
    }
}

/// Generic OmniVision OV5647 2-lane MIPI-CSI camera sensor driver over I2C.
#[derive(Debug)]
pub struct Ov5647<I> {
    bus: I,
    config: SensorConfig,
    mode: Option<Mode>,
    vts: u16,
}

impl<I> Ov5647<I> {
    /// Creates a driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config` has an invalid 7-bit I2C address or virtual channel.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !config.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            config,
            mode: None,
            vts: 0,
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

    /// Vertical blanking lines (`vts - mode.height`) for the currently programmed [`Mode`].
    pub const fn vblank(&self) -> Option<u16> {
        match self.mode {
            Some(mode) => Some(mode.info().vblank_for_vts(self.vts)),
            None => None,
        }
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
        let max_lines = self.vts.saturating_sub(4).max(EXPOSURE_MIN);
        Ok(lines.min(max_lines))
    }

    fn budget_capped_lines(&self, desired_us: u32, vblank_guard_us: u32) -> Result<u16> {
        let mode = self.mode.ok_or(Status::INVALID_ARGUMENT)?;
        Ok(mode
            .info()
            .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us))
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

impl<I> SensorTimingInfo for Ov5647<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        let Some(mode) = self.mode else {
            return SensorClockProfile::ZERO;
        };
        let info = mode.info();
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match mode {
            Mode::Vga640x480Raw10 | Mode::Vga640x480Raw8 => (25_000_000, 44, 2, 10),
            Mode::Hd720pRaw10
            | Mode::Hd720pRaw8
            | Mode::Binned1280x960Raw10
            | Mode::Binned1280x960Raw8
            | Mode::Binned1296x972Raw10
            | Mode::Binned1296x972Raw8
            | Mode::Hd1080pRaw10
            | Mode::Hd1080pRaw8 => (25_000_000, 98, 3, 10),
            Mode::Full2592x1944Raw10 | Mode::Full2592x1944Raw8 => (25_000_000, 70, 2, 10),
        };
        let bpp = match info.format {
            RawFormat::Raw8 => 8,
            RawFormat::Raw10 => 10,
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: info.hts,
            vts: self.vts,
            active_height: info.height,
            bpp,
            lanes: 2,
        }
    }
}

impl<I: I2c> Ov5647<I> {
    /// Reads the 16-bit chip ID (`CHIP_ID_H` `0x300A` and `CHIP_ID_L` `0x300B`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_H)?;
        let lo = self.read_reg(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies that the device at `config.address` reports [`CHIP_ID`] (`0x5647`) without
    /// modifying any register. Returns `NO_DEVICE` on a mismatched ID.
    pub fn probe(&mut self) -> Result<()> {
        if self.chip_id()? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Probes the sensor, writes the verified 2-lane MIPI-CSI register table for `mode`, selects
    /// RAW8/RAW10 packing and virtual channel, and leaves the MIPI lanes in LP-11 stream-off
    /// ready for [`stream_on`](Self::stream_on).
    ///
    /// If `chip_id()` does not equal `0x5647`, returns `NO_DEVICE` without writing any register.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;

        for &(addr, val) in mode.reg_table() {
            self.write_reg(addr, val)?;
            if addr == reg::SW_RESET && val != 0 {
                delay.delay_ms(SW_RESET_WAIT_MS);
            }
        }
        for &(addr, val) in mode.window_overrides() {
            self.write_reg(addr, val)?;
        }

        let pll_ctrl0 = match mode.info().format {
            RawFormat::Raw8 => PLL_CTRL0_RAW8,
            RawFormat::Raw10 => PLL_CTRL0_RAW10,
        };
        self.write_reg(reg::PLL_CTRL0, pll_ctrl0)?;

        // Program MIPI CSI-2 virtual channel in bits [7:6].
        let ctrl14 = self.read_reg(reg::MIPI_CTRL14)?;
        let next_ctrl14 = (ctrl14 & 0x3F) | (self.config.virtual_channel << 6);
        self.write_reg(reg::MIPI_CTRL14, next_ctrl14)?;

        // Ensure default mode VTS is programmed explicitly.
        self.set_vts(mode.info().vts)?;

        // Leave MIPI lanes cleanly in LP-11 idle until the caller starts the CSI receiver and
        // invokes stream_on().
        self.stream_off()?;
        self.mode = Some(mode);
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`MIPI_CTRL00`, `FRAME_OFF_NUMBER = 0x00`, `PAD_OUT = 0x00`,
    /// `SW_STANDBY = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        let mut ctrl00 = MIPI_CTRL00_BUS_IDLE;
        if self.config.non_continuous_clock {
            ctrl00 |= MIPI_CTRL00_CLOCK_LANE_GATE | MIPI_CTRL00_LINE_SYNC_ENABLE;
        }
        self.write_reg(reg::SW_STANDBY, 0x01)?;
        self.write_reg(reg::MIPI_CTRL00, ctrl00)?;
        self.write_reg(reg::FRAME_OFF_NUMBER, 0x00)?;
        self.write_reg(reg::PAD_OUT, 0x00)
    }

    /// Stops MIPI-CSI streaming and puts lanes into LP-11 idle (`MIPI_CTRL00 = 0x25`,
    /// `FRAME_OFF_NUMBER = 0x0F`, `PAD_OUT = 0x01`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(
            reg::MIPI_CTRL00,
            MIPI_CTRL00_CLOCK_LANE_GATE | MIPI_CTRL00_BUS_IDLE | MIPI_CTRL00_CLOCK_LANE_DISABLE,
        )?;
        self.write_reg(reg::FRAME_OFF_NUMBER, 0x0F)?;
        self.write_reg(reg::PAD_OUT, 0x01)
    }

    /// Sets manual (`true`) or automatic (`false`) exposure (AEC) and gain (AGC) in `0x3503`.
    pub fn set_manual_controls(&mut self, manual_exposure: bool, manual_gain: bool) -> Result<()> {
        let cur = self.read_reg(reg::AEC_AGC)?;
        let mut next = cur & !(AEC_MANUAL_BIT | AGC_MANUAL_BIT);
        if manual_exposure {
            next |= AEC_MANUAL_BIT;
        }
        if manual_gain {
            next |= AGC_MANUAL_BIT;
        }
        self.write_reg(reg::AEC_AGC, next)
    }

    /// Sets exposure in whole lines (`4..=65535`; written to `0x3500..=0x3502` with zero
    /// fractional-line nibble per Linux `ov5647_s_exposure`).
    pub fn set_exposure(&mut self, lines: u16) -> Result<()> {
        if lines < EXPOSURE_MIN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::EXP_HI, ((lines >> 12) & 0x0F) as u8)?;
        self.write_reg(reg::EXP_MID, ((lines >> 4) & 0xFF) as u8)?;
        self.write_reg(reg::EXP_LO, ((lines & 0x0F) << 4) as u8)
    }

    /// Sets 10-bit analogue gain (`0..=1023`, where `16` = 1x gain; written to `0x350A..=0x350B`).
    pub fn set_gain(&mut self, gain: u16) -> Result<()> {
        if gain > GAIN_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::GAIN_HI, ((gain >> 8) & 0x03) as u8)?;
        self.write_reg(reg::GAIN_LO, (gain & 0xFF) as u8)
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
    /// `vblank_guard_us` and the OV5647 `VTS - 4` margin so auto-exposure never slows down
    /// high-FPS modes. Returns the programmed exposure in whole lines, or `INVALID_ARGUMENT` if
    /// no mode has been configured yet.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self.budget_capped_lines(desired_us, vblank_guard_us)?;
        self.set_exposure(lines)?;
        Ok(lines)
    }

    /// Sets analogue gain from a Q8.8 fixed-point multiplier (`256` = `1.0x`, `512` = `2.0x`),
    /// returning the programmed 10-bit register value (`0..=GAIN_MAX`).
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain(reg_val)?;
        Ok(reg_val)
    }

    /// Sets vertical total size (`VTS`, `1..=32767`; written to `0x380E..=0x380F`).
    pub fn set_vts(&mut self, vts: u16) -> Result<()> {
        if vts == 0 || vts > VTS_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [hi, lo] = vts.to_be_bytes();
        self.write_reg(reg::VTS_HI, hi)?;
        self.write_reg(reg::VTS_LO, lo)?;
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

    /// Enables or disables horizontal mirror in `TIMING_TC_REG21` (`0x3821`, bits `[2:1]`),
    /// preserving the horizontal binning bit.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let cur = self.read_reg(reg::TIMING_TC_REG21)?;
        let next = if flip {
            cur | FLIP_MASK
        } else {
            cur & !FLIP_MASK
        };
        self.write_reg(reg::TIMING_TC_REG21, next)
    }

    /// Enables or disables vertical flip in `TIMING_TC_REG20` (`0x3820`, bits `[2:1]`),
    /// preserving the vertical binning and upper timing bits.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let cur = self.read_reg(reg::TIMING_TC_REG20)?;
        let next = if flip {
            cur | FLIP_MASK
        } else {
            cur & !FLIP_MASK
        };
        self.write_reg(reg::TIMING_TC_REG20, next)
    }

    /// Selects a built-in ISP test pattern (`ISP_CTRL3D`, `0x503D`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::ISP_CTRL3D, pattern as u8)
    }

    /// Reads the programmed whole-line exposure from `EXP_HI..=EXP_LO` (`0x3500..=0x3502`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::EXP_HI)?;
        let mid = self.read_reg(reg::EXP_MID)?;
        let lo = self.read_reg(reg::EXP_LO)?;
        Ok(((u16::from(hi & 0x0F)) << 12) | (u16::from(mid) << 4) | u16::from(lo >> 4))
    }

    /// Reads the programmed exposure in microseconds against the active [`Mode`] timing.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        let mode = self.mode.ok_or(Status::INVALID_ARGUMENT)?;
        let lines = self.read_exposure_lines()?;
        Ok(mode.info().lines_to_exposure_us(lines))
    }

    /// Reads the programmed 10-bit analogue gain register from `GAIN_HI..=GAIN_LO` (`0x350A..=0x350B`).
    pub fn read_gain(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::GAIN_HI)?;
        let lo = self.read_reg(reg::GAIN_LO)?;
        Ok(((u16::from(hi & 0x03)) << 8) | u16::from(lo))
    }

    /// Reads the programmed analogue gain converted to Q8.8 fixed-point (`256` = `1.0x`).
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        Ok(gain_reg_to_q8(self.read_gain()?))
    }

    /// Reads `(manual_exposure, manual_gain)` flags from `AEC_AGC` (`0x3503`).
    pub fn read_manual_controls(&mut self) -> Result<(bool, bool)> {
        let cur = self.read_reg(reg::AEC_AGC)?;
        Ok(((cur & AEC_MANUAL_BIT) != 0, (cur & AGC_MANUAL_BIT) != 0))
    }

    /// Reads `(hflip, vflip)` flags from `TIMING_TC_REG21` (`0x3821`) and `TIMING_TC_REG20` (`0x3820`).
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        let h = (self.read_reg(reg::TIMING_TC_REG21)? & FLIP_MASK) == FLIP_MASK;
        let v = (self.read_reg(reg::TIMING_TC_REG20)? & FLIP_MASK) == FLIP_MASK;
        Ok((h, v))
    }

    /// Reads one 8-bit register at a 16-bit big-endian SCCB/I2C address.
    pub fn read_reg(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .map_err(i2c_status)?;
        Ok(out[0])
    }

    /// Writes one 8-bit register at a 16-bit big-endian SCCB/I2C address.
    pub fn write_reg(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov5647<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_H).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.chip_id_async().await? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;

        for &(addr, val) in mode.reg_table() {
            self.write_reg_async(addr, val).await?;
            if addr == reg::SW_RESET && val != 0 {
                delay.delay_ms(SW_RESET_WAIT_MS).await;
            }
        }
        for &(addr, val) in mode.window_overrides() {
            self.write_reg_async(addr, val).await?;
        }

        let pll_ctrl0 = match mode.info().format {
            RawFormat::Raw8 => PLL_CTRL0_RAW8,
            RawFormat::Raw10 => PLL_CTRL0_RAW10,
        };
        self.write_reg_async(reg::PLL_CTRL0, pll_ctrl0).await?;

        let ctrl14 = self.read_reg_async(reg::MIPI_CTRL14).await?;
        let next_ctrl14 = (ctrl14 & 0x3F) | (self.config.virtual_channel << 6);
        self.write_reg_async(reg::MIPI_CTRL14, next_ctrl14).await?;

        self.set_vts_async(mode.info().vts).await?;
        self.stream_off_async().await?;
        self.mode = Some(mode);
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        let mut ctrl00 = MIPI_CTRL00_BUS_IDLE;
        if self.config.non_continuous_clock {
            ctrl00 |= MIPI_CTRL00_CLOCK_LANE_GATE | MIPI_CTRL00_LINE_SYNC_ENABLE;
        }
        self.write_reg_async(reg::SW_STANDBY, 0x01).await?;
        self.write_reg_async(reg::MIPI_CTRL00, ctrl00).await?;
        self.write_reg_async(reg::FRAME_OFF_NUMBER, 0x00).await?;
        self.write_reg_async(reg::PAD_OUT, 0x00).await
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(
            reg::MIPI_CTRL00,
            MIPI_CTRL00_CLOCK_LANE_GATE | MIPI_CTRL00_BUS_IDLE | MIPI_CTRL00_CLOCK_LANE_DISABLE,
        )
        .await?;
        self.write_reg_async(reg::FRAME_OFF_NUMBER, 0x0F).await?;
        self.write_reg_async(reg::PAD_OUT, 0x01).await
    }

    /// Async twin of [`set_manual_controls`](Self::set_manual_controls).
    pub async fn set_manual_controls_async(
        &mut self,
        manual_exposure: bool,
        manual_gain: bool,
    ) -> Result<()> {
        let cur = self.read_reg_async(reg::AEC_AGC).await?;
        let mut next = cur & !(AEC_MANUAL_BIT | AGC_MANUAL_BIT);
        if manual_exposure {
            next |= AEC_MANUAL_BIT;
        }
        if manual_gain {
            next |= AGC_MANUAL_BIT;
        }
        self.write_reg_async(reg::AEC_AGC, next).await
    }

    /// Async twin of [`set_exposure`](Self::set_exposure).
    pub async fn set_exposure_async(&mut self, lines: u16) -> Result<()> {
        if lines < EXPOSURE_MIN {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::EXP_HI, ((lines >> 12) & 0x0F) as u8)
            .await?;
        self.write_reg_async(reg::EXP_MID, ((lines >> 4) & 0xFF) as u8)
            .await?;
        self.write_reg_async(reg::EXP_LO, ((lines & 0x0F) << 4) as u8)
            .await
    }

    /// Async twin of [`set_gain`](Self::set_gain).
    pub async fn set_gain_async(&mut self, gain: u16) -> Result<()> {
        if gain > GAIN_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::GAIN_HI, ((gain >> 8) & 0x03) as u8)
            .await?;
        self.write_reg_async(reg::GAIN_LO, (gain & 0xFF) as u8)
            .await
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.clamp_exposure_us(exposure_us)?;
        self.set_exposure_async(lines).await?;
        Ok(lines)
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self.budget_capped_lines(desired_us, vblank_guard_us)?;
        self.set_exposure_async(lines).await?;
        Ok(lines)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain_async(reg_val).await?;
        Ok(reg_val)
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<()> {
        if vts == 0 || vts > VTS_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [hi, lo] = vts.to_be_bytes();
        self.write_reg_async(reg::VTS_HI, hi).await?;
        self.write_reg_async(reg::VTS_LO, lo).await?;
        self.vts = vts;
        Ok(())
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let info = self.mode.ok_or(Status::INVALID_ARGUMENT)?.info();
        let vts = info
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        self.set_vts_async(vts).await?;
        Ok(info.frame_rate_hz_x10(vts))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::TIMING_TC_REG21).await?;
        let next = if flip {
            cur | FLIP_MASK
        } else {
            cur & !FLIP_MASK
        };
        self.write_reg_async(reg::TIMING_TC_REG21, next).await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::TIMING_TC_REG20).await?;
        let next = if flip {
            cur | FLIP_MASK
        } else {
            cur & !FLIP_MASK
        };
        self.write_reg_async(reg::TIMING_TC_REG20, next).await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::ISP_CTRL3D, pattern as u8).await
    }

    /// Async twin of [`read_exposure_lines`](Self::read_exposure_lines).
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::EXP_HI).await?;
        let mid = self.read_reg_async(reg::EXP_MID).await?;
        let lo = self.read_reg_async(reg::EXP_LO).await?;
        Ok(((u16::from(hi & 0x0F)) << 12) | (u16::from(mid) << 4) | u16::from(lo >> 4))
    }

    /// Async twin of [`read_exposure_us`](Self::read_exposure_us).
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        let mode = self.mode.ok_or(Status::INVALID_ARGUMENT)?;
        let lines = self.read_exposure_lines_async().await?;
        Ok(mode.info().lines_to_exposure_us(lines))
    }

    /// Async twin of [`read_gain`](Self::read_gain).
    pub async fn read_gain_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::GAIN_HI).await?;
        let lo = self.read_reg_async(reg::GAIN_LO).await?;
        Ok(((u16::from(hi & 0x03)) << 8) | u16::from(lo))
    }

    /// Async twin of [`read_gain_q8`](Self::read_gain_q8).
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        Ok(gain_reg_to_q8(self.read_gain_async().await?))
    }

    /// Async twin of [`read_manual_controls`](Self::read_manual_controls).
    pub async fn read_manual_controls_async(&mut self) -> Result<(bool, bool)> {
        let cur = self.read_reg_async(reg::AEC_AGC).await?;
        Ok(((cur & AEC_MANUAL_BIT) != 0, (cur & AGC_MANUAL_BIT) != 0))
    }

    /// Async twin of [`read_flips`](Self::read_flips).
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        let h = (self.read_reg_async(reg::TIMING_TC_REG21).await? & FLIP_MASK) == FLIP_MASK;
        let v = (self.read_reg_async(reg::TIMING_TC_REG20).await? & FLIP_MASK) == FLIP_MASK;
        Ok((h, v))
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut out = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut out)
            .await
            .map_err(i2c_status)?;
        Ok(out[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .await
            .map_err(i2c_status)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

impl<I: I2c> CameraControl for Ov5647<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov5647::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov5647::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov5647::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov5647::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov5647::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov5647::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov5647::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov5647<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov5647::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov5647::max_exposure_us(self, vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov5647::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov5647<I> {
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
        Ov5647::frame_period_us(self).unwrap_or(0)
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
        Ov5647::set_vts(self, clamped)?;
        Ok(clamped)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov5647<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov5647::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov5647::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov5647::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov5647::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov5647::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov5647::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov5647::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov5647<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov5647::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov5647::max_exposure_us(self, vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov5647::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov5647<I> {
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
        Ov5647::frame_period_us(self).unwrap_or(0)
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
        Ov5647::set_vts_async(self, clamped).await?;
        Ok(clamped)
    }
}
