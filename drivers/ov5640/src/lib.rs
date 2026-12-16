//! Generic, board-agnostic OmniVision OV5640 5 MP MIPI-CSI / DVP CMOS image sensor driver
//! over I2C / SCCB (`0x3C`, 16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports `VGA` (`640x480` @ 60 FPS), `720p` (`1280x720` @ 60 FPS), and `1080p` (`1920x1080` @
//! 30 FPS) output modes, `RGB565` / `YUV422` / `RAW8` / `JPEG` output formats, MIPI-CSI and DVP
//! bus interface selection, pure-32-bit chunked-division exposure/VTS/FPS/gain controls (zero
//! floating-point codegen, zero `__udivdi3`, zero steady-state allocations), flips, test patterns,
//! and custom board register tables via [`Ov5640::init_with_table`]. Implements [`CameraControl`]
//! and [`AsyncCameraControl`].
//!
//! Register addresses, chip ID (`0x300A`/`0x300B` = `0x5640`), `SYSTEM_CTRL0` (`0x3008`),
//! mode geometry (`640x480`, `1280x720`, `1920x1080`), 20-bit 1/16-line exposure packing
//! (`0x3500..=0x3502`), 10-bit `1/16x` analog gain (`0x350A`/`0x350B`), format control
//! (`0x4300`/`0x501F`/`0x4407`), flips (`0x3820`/`0x3821`), and test pattern (`0x503D`) are
//! transcribed from the OmniVision OV5640 Datasheet (Rev. 2.03) and Linux v6.12
//! `drivers/media/i2c/ov5640.c`.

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

/// Default 7-bit I2C / SCCB address of the OmniVision OV5640 (`0x3C`; 8-bit `0x78`/`0x79`).
pub const DEFAULT_ADDRESS: u8 = 0x3C;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x300A` = `0x56`, `CHIP_ID_LO` `0x300B` = `0x40`).
pub const CHIP_ID: u16 = 0x5640;

/// Full sensor pixel array width (2592).
pub const ARRAY_WIDTH: u16 = 2592;
/// Full sensor pixel array height (1944).
pub const ARRAY_HEIGHT: u16 = 1944;

/// Pixel clock for `VGA @ 60 FPS` (`61.44 MHz = 32768 * 1875`).
pub const PIXEL_RATE_VGA60_HZ: u32 = 61_440_000;
/// Pixel clock for `720p @ 60 FPS` and `1080p @ 30 FPS` (`84 MHz = 128 * 125 * 5250`).
pub const PIXEL_RATE_HD_HZ: u32 = 84_000_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x380E`/`0x380F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum exposure in whole lines.
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure in whole lines (Linux `ov5640.c`: `4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Minimum linear 10-bit analog gain code (`0x0010` = `1.0x`).
pub const AGAIN_MIN: u16 = 0x0010;
/// Maximum linear 10-bit analog gain code (`0x03FF` = `63.9375x`).
pub const AGAIN_MAX: u16 = 0x03FF;

/// Minimum JPEG quantization scale (`0x4407`).
pub const JPEG_QS_MIN: u8 = 4;
/// Maximum JPEG quantization scale (`0x4407`).
pub const JPEG_QS_MAX: u8 = 63;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// `TIMING_TC_REG20` (`0x3820`) vertical flip bitmask (`0x06`, Linux `ov5640.c`).
const VFLIP_MASK: u8 = 0x06;
/// `TIMING_TC_REG21` (`0x3821`) horizontal mirror bitmask (`0x06`, Linux `ov5640.c`).
const HFLIP_MASK: u8 = 0x06;

/// OmniVision OV5640 16-bit register map (OV5640 Datasheet Rev. 2.03 / Linux v6.12 `ov5640.c`).
pub mod reg {
    /// System control 0 (`0x82` soft reset, `0x42` software standby, `0x02` streaming).
    pub const SYSTEM_CTRL0: u16 = 0x3008;
    /// Chip ID high byte (`0x56`).
    pub const CHIP_ID_HI: u16 = 0x300A;
    /// Chip ID low byte (`0x40`).
    pub const CHIP_ID_LO: u16 = 0x300B;
    /// Interface mode select (`0x45` 2-lane MIPI, `0x58` DVP parallel).
    pub const IO_MIPI_CTRL00: u16 = 0x300E;
    /// Output pad enable 0 (`0x00` MIPI, `0xFF` DVP).
    pub const PAD_OUTPUT_EN01: u16 = 0x3017;
    /// Output pad enable 1 (`0x00` MIPI, `0xFF` DVP).
    pub const PAD_OUTPUT_EN02: u16 = 0x3018;
    /// Group parameter access (`0x00` start group 0, `0x10` end, `0xA0` launch).
    pub const GROUP_ACCESS: u16 = 0x3212;
    /// Exposure high byte (bits `[3:0]` = `raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3500;
    /// Exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3501;
    /// Exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3502;
    /// AEC/AGC manual control (`bit 0` = manual exposure, `bit 1` = manual gain).
    pub const AEC_PK_MANUAL: u16 = 0x3503;
    /// Real gain high byte (bits `[1:0]` = `gain[9:8]`).
    pub const REAL_GAIN_HI: u16 = 0x350A;
    /// Real gain low byte (`gain[7:0]`, `1/16x` linear steps).
    pub const REAL_GAIN_LO: u16 = 0x350B;
    /// Array X start address high byte.
    pub const TIMING_HS_HI: u16 = 0x3800;
    /// Array Y start address high byte.
    pub const TIMING_VS_HI: u16 = 0x3802;
    /// Array X end address high byte.
    pub const TIMING_HW_HI: u16 = 0x3804;
    /// Array Y end address high byte.
    pub const TIMING_VH_HI: u16 = 0x3806;
    /// Output width (`DVPHO`) high byte.
    pub const TIMING_DVPHO_HI: u16 = 0x3808;
    /// Output height (`DVPVO`) high byte.
    pub const TIMING_DVPVO_HI: u16 = 0x380A;
    /// Horizontal total size (`HTS`) high byte.
    pub const TIMING_HTS_HI: u16 = 0x380C;
    /// Vertical total size (`VTS`) high byte.
    pub const TIMING_VTS_HI: u16 = 0x380E;
    /// Horizontal subsampling increment.
    pub const TIMING_X_INC: u16 = 0x3814;
    /// Vertical subsampling increment.
    pub const TIMING_Y_INC: u16 = 0x3815;
    /// Vertical flip (`0x06`) and vertical binning (`0x01`).
    pub const TIMING_TC_REG20: u16 = 0x3820;
    /// Horizontal mirror (`0x06`) and horizontal binning (`0x01`).
    pub const TIMING_TC_REG21: u16 = 0x3821;
    /// Output formatter format select (`0x61` RGB565, `0x30` YUV422, `0xF8` RAW8, `0x30` JPEG).
    pub const FORMAT_CONTROL00: u16 = 0x4300;
    /// JPEG quantization scale (`4..=63`).
    pub const JPEG_QS: u16 = 0x4407;
    /// MIPI control 00 (`0x04` gated clock, `0x24` free-running).
    pub const MIPI_CTRL00: u16 = 0x4800;
    /// ISP format mux (`0x01` RGB, `0x00` YUV/JPEG, `0x02` RAW).
    pub const ISP_FORMAT_MUX: u16 = 0x501F;
    /// Pre-ISP test pattern control (`0x00` off, `0x80` color bars, `0x81` random, `0x82` squares).
    pub const PRE_ISP_TEST_SET1: u16 = 0x503D;

    /// `SYSTEM_CTRL0` streaming value (`MIPI/DVP active`).
    pub const SYS_STREAM_ON: u8 = 0x02;
    /// `SYSTEM_CTRL0` software standby value.
    pub const SYS_STANDBY: u8 = 0x42;
    /// `SYSTEM_CTRL0` software reset value.
    pub const SYS_SW_RESET: u8 = 0x82;
}

/// One 16-bit register / 8-bit value pair for mode and initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 16-bit big-endian register address.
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

/// Physical video bus interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Interface {
    /// 2-lane MIPI CSI-2 serial interface.
    #[default]
    Mipi2Lane,
    /// 8-bit parallel DVP interface.
    Dvp,
}

/// Supported OV5640 output pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 16-bit `RGB565`.
    #[default]
    Rgb565,
    /// 16-bit `YUV422` (`YUYV`).
    Yuv422,
    /// 16-bit `YUV422` (`UYVY`).
    Uyvy,
    /// 8-bit raw Bayer (`BGGR`).
    Raw8,
    /// Hardware-compressed `JPEG` bitstream.
    Jpeg,
}

impl PixelFormat {
    const fn format_regs(self) -> (u8, u8) {
        // (FORMAT_CONTROL00 0x4300, ISP_FORMAT_MUX 0x501F) per Linux ov5640.c
        match self {
            Self::Rgb565 => (0x61, 0x01),
            Self::Yuv422 => (0x30, 0x00),
            Self::Uyvy => (0x32, 0x00),
            Self::Raw8 => (0xF8, 0x02),
            Self::Jpeg => (0x30, 0x00),
        }
    }
}

/// Built-in OV5640 output modes (Linux v6.12 `drivers/media/i2c/ov5640.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// `320x240` @ 60.0 FPS (2x2 subsampled + ISP scaled).
    Qvga320x240,
    /// `640x480` @ 60.0 FPS (2x2 subsampled).
    Vga640x480,
    /// `1280x720` @ 60.0 FPS (cropped + 2x2 subsampled).
    #[default]
    Hd720p,
    /// `1920x1080` @ 30.0 FPS (1:1 cropped).
    Fhd1080p,
}

/// Mode register table for `QVGA 320x240 @ 60 FPS` (2x2 subsampled + ISP scaled).
pub const MODE_QVGA_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x04),
    RegVal::new(0x3804, 0x0A),
    RegVal::new(0x3805, 0x3F),
    RegVal::new(0x3806, 0x07),
    RegVal::new(0x3807, 0x9B),
    RegVal::new(0x3808, 0x01),
    RegVal::new(0x3809, 0x40), // DVPHO = 320
    RegVal::new(0x380A, 0x00),
    RegVal::new(0x380B, 0xF0), // DVPVO = 240
    RegVal::new(0x380C, 0x07),
    RegVal::new(0x380D, 0x68), // HTS = 1896
    RegVal::new(0x380E, 0x02),
    RegVal::new(0x380F, 0x1C), // VTS = 540 -> 60.0 FPS @ 61.44 MHz
    RegVal::new(0x3814, 0x31),
    RegVal::new(0x3815, 0x31),
    RegVal::new(0x3820, 0x41),
    RegVal::new(0x3821, 0x07),
];

/// Mode register table for `VGA 640x480 @ 60 FPS` (Linux `ov5640.c`).
pub const MODE_VGA_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x04),
    RegVal::new(0x3804, 0x0A),
    RegVal::new(0x3805, 0x3F),
    RegVal::new(0x3806, 0x07),
    RegVal::new(0x3807, 0x9B),
    RegVal::new(0x3808, 0x02),
    RegVal::new(0x3809, 0x80),
    RegVal::new(0x380A, 0x01),
    RegVal::new(0x380B, 0xE0),
    RegVal::new(0x380C, 0x07),
    RegVal::new(0x380D, 0x68), // HTS = 1896
    RegVal::new(0x380E, 0x02),
    RegVal::new(0x380F, 0x1C), // VTS = 540 -> 60.0 FPS @ 61.44 MHz
    RegVal::new(0x3814, 0x31),
    RegVal::new(0x3815, 0x31),
    RegVal::new(0x3820, 0x41),
    RegVal::new(0x3821, 0x07),
];

/// Mode register table for `720p 1280x720 @ 60 FPS` (Linux `ov5640.c`).
pub const MODE_720P_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0xFA),
    RegVal::new(0x3804, 0x0A),
    RegVal::new(0x3805, 0x3F),
    RegVal::new(0x3806, 0x06),
    RegVal::new(0x3807, 0xA9),
    RegVal::new(0x3808, 0x05),
    RegVal::new(0x3809, 0x00),
    RegVal::new(0x380A, 0x02),
    RegVal::new(0x380B, 0xD0),
    RegVal::new(0x380C, 0x07),
    RegVal::new(0x380D, 0x64), // HTS = 1892
    RegVal::new(0x380E, 0x02),
    RegVal::new(0x380F, 0xE4), // VTS = 740 -> 60.0 FPS @ 84 MHz
    RegVal::new(0x3814, 0x31),
    RegVal::new(0x3815, 0x31),
    RegVal::new(0x3820, 0x41),
    RegVal::new(0x3821, 0x07),
];

/// Mode register table for `1080p 1920x1080 @ 30 FPS` (Linux `ov5640.c`).
pub const MODE_1080P_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x01),
    RegVal::new(0x3801, 0x50),
    RegVal::new(0x3802, 0x01),
    RegVal::new(0x3803, 0xB2),
    RegVal::new(0x3804, 0x08),
    RegVal::new(0x3805, 0xEF),
    RegVal::new(0x3806, 0x05),
    RegVal::new(0x3807, 0xF1),
    RegVal::new(0x3808, 0x07),
    RegVal::new(0x3809, 0x80),
    RegVal::new(0x380A, 0x04),
    RegVal::new(0x380B, 0x38),
    RegVal::new(0x380C, 0x09),
    RegVal::new(0x380D, 0xC4), // HTS = 2500
    RegVal::new(0x380E, 0x04),
    RegVal::new(0x380F, 0x60), // VTS = 1120 -> 30.0 FPS @ 84 MHz
    RegVal::new(0x3814, 0x11),
    RegVal::new(0x3815, 0x11),
    RegVal::new(0x3820, 0x40),
    RegVal::new(0x3821, 0x06),
];

impl Mode {
    /// Returns the mode's pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hts: 1_896,
                default_vts: 540,
                min_vts: 264,
                pixel_rate_hz: PIXEL_RATE_VGA60_HZ,
                tc20_base: 0x41,
                tc21_base: 0x01,
            },
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hts: 1_896,
                default_vts: 540,
                min_vts: 504,
                pixel_rate_hz: PIXEL_RATE_VGA60_HZ,
                tc20_base: 0x41,
                tc21_base: 0x01,
            },
            Self::Hd720p => ModeInfo {
                width: 1280,
                height: 720,
                hts: 1_892,
                default_vts: 740,
                min_vts: 740,
                pixel_rate_hz: PIXEL_RATE_HD_HZ,
                tc20_base: 0x41,
                tc21_base: 0x01,
            },
            Self::Fhd1080p => ModeInfo {
                width: 1920,
                height: 1080,
                hts: 2_500,
                default_vts: 1_120,
                min_vts: 1_120,
                pixel_rate_hz: PIXEL_RATE_HD_HZ,
                tc20_base: 0x40,
                tc21_base: 0x00,
            },
        }
    }

    /// Returns the built-in register table for this mode.
    pub const fn regs(self) -> &'static [RegVal] {
        match self {
            Self::Qvga320x240 => MODE_QVGA_REGS,
            Self::Vga640x480 => MODE_VGA_REGS,
            Self::Hd720p => MODE_720P_REGS,
            Self::Fhd1080p => MODE_1080P_REGS,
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
    /// Base `TIMING_TC_REG20` (`0x3820`) without flip bits.
    pub tc20_base: u8,
    /// Base `TIMING_TC_REG21` (`0x3821`) without mirror bits.
    pub tc21_base: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole exposure lines clamped to
    /// `[EXPOSURE_MIN, VTS_MAX]`, using pure 32-bit chunked division (zero `__udivdi3`).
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_VGA60_HZ {
            // 61_440_000 = 32_768 * 1_875 -> exact 32-bit chunked division.
            div_u64_by_u16(rounded >> 15, 1_875)
        } else if self.pixel_rate_hz == PIXEL_RATE_HD_HZ {
            // 84_000_000 = 128 * 125 * 5_250 -> exact 32-bit chunked division.
            div_u64_by_u16(div_u64_by_u16(rounded >> 7, 125), 5_250)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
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
    /// frame period minus `vblank_guard_us` and the OV5640 `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 4, EXPOSURE_MIN)` and
    /// never stretches frame duration during auto-exposure updates.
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
    /// the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

const _: () = {
    let qvga = Mode::Qvga320x240.info();
    let vga = Mode::Vga640x480.info();
    let hd = Mode::Hd720p.info();
    let fhd = Mode::Fhd1080p.info();
    assert!(qvga.frame_period_us(qvga.default_vts) > 16_000);
    assert!(
        qvga.max_exposure_us(qvga.default_vts, 500) <= qvga.frame_period_us(qvga.default_vts) - 500
    );
    assert!(vga.frame_period_us(vga.default_vts) > 16_000);
    assert!(
        vga.max_exposure_us(vga.default_vts, 500) <= vga.frame_period_us(vga.default_vts) - 500
    );
    assert!(hd.frame_period_us(hd.default_vts) > 16_000);
    assert!(hd.max_exposure_us(hd.default_vts, 500) <= hd.frame_period_us(hd.default_vts) - 500);
    assert!(
        hd.budget_capped_exposure_lines(hd.default_vts, u32::MAX, 0)
            <= hd.default_vts - EXPOSURE_MARGIN
    );
    assert!(fhd.frame_period_us(fhd.default_vts) > 33_000);
    assert!(
        fhd.max_exposure_us(fhd.default_vts, 500) <= fhd.frame_period_us(fhd.default_vts) - 500
    );
    assert!(
        fhd.budget_capped_exposure_lines(fhd.default_vts, u32::MAX, 0)
            <= fhd.default_vts - EXPOSURE_MARGIN
    );
};

/// Built-in test pattern modes (`reg::PRE_ISP_TEST_SET1`, `0x503D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled = 0x00,
    /// Color bars.
    ColorBars = 0x80,
    /// Random data.
    Random = 0x81,
    /// Square checkerboard pattern.
    Squares = 0x82,
    /// Black image.
    Black = 0x83,
}

/// Sensor hardware configuration for [`Ov5640::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (`0x3C` default).
    pub address: u8,
    /// MIPI-CSI 2-lane or parallel DVP interface.
    pub interface: Interface,
    /// Output pixel format.
    pub pixel_format: PixelFormat,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            interface: Interface::Mipi2Lane,
            pixel_format: PixelFormat::Rgb565,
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
            interface: Interface::Mipi2Lane,
            pixel_format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets bus interface and pixel format.
    pub const fn with_interface_and_format(
        mut self,
        interface: Interface,
        pixel_format: PixelFormat,
    ) -> Self {
        self.interface = interface;
        self.pixel_format = pixel_format;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Encodes whole exposure `lines` into the 3-byte `0x3500..=0x3502` burst (`lines << 4`).
pub const fn pack_exposure_lines(lines: u16) -> [u8; 3] {
    let raw = (lines as u32) << 4;
    [
        ((raw >> 16) & 0x0F) as u8,
        ((raw >> 8) & 0xFF) as u8,
        (raw & 0xFF) as u8,
    ]
}

/// Decodes a 3-byte `0x3500..=0x3502` burst back to whole exposure lines.
pub const fn unpack_exposure_lines(bytes: [u8; 3]) -> u16 {
    let raw = (((bytes[0] & 0x0F) as u32) << 16) | ((bytes[1] as u32) << 8) | (bytes[2] as u32);
    (raw >> 4) as u16
}

/// Converts a Q8.8 gain multiplier (`256` = `1.0x`) into a 10-bit `1/16x` OV5640 gain code
/// (`0x0010..=0x03FF`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u16 {
    let code = ((gain_q8 as u32) + 8) >> 4;
    if code < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if code > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        code as u16
    }
}

/// Generic OmniVision OV5640 5 MP MIPI-CSI / DVP camera driver.
#[derive(Debug)]
pub struct Ov5640<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gain_code: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov5640<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Hd720p.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts.saturating_sub(EXPOSURE_MARGIN),
            gain_code: AGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x3C`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Hd720p.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                interface: Interface::Mipi2Lane,
                pixel_format: PixelFormat::Rgb565,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_code: AGAIN_MIN,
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

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the active [`PixelFormat`].
    pub const fn pixel_format(&self) -> PixelFormat {
        self.config.pixel_format
    }

    /// Returns the current `VTS`.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the active frame period in microseconds.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts)
    }

    /// Returns the maximum safe exposure in microseconds that fits within the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Returns the current 10-bit gain register code (`0x0010..=0x03FF`).
    pub const fn gain_code(&self) -> u16 {
        self.gain_code
    }

    /// Returns whether streaming is active.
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

    fn tc20_value(&self) -> u8 {
        if self.vflip {
            self.mode.tc20_base | VFLIP_MASK
        } else {
            self.mode.tc20_base & !VFLIP_MASK
        }
    }

    fn tc21_value(&self) -> u8 {
        if self.hflip {
            self.mode.tc21_base | HFLIP_MASK
        } else {
            self.mode.tc21_base & !HFLIP_MASK
        }
    }
}

impl<I> SensorTimingInfo for Ov5640<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_VGA60_HZ => (24_000_000, 64, 5, 5),
            PIXEL_RATE_HD_HZ => (24_000_000, 28, 2, 4),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.pixel_format {
            PixelFormat::Rgb565 | PixelFormat::Yuv422 | PixelFormat::Uyvy => 16,
            PixelFormat::Raw8 | PixelFormat::Jpeg => 8,
        };
        let lanes = match self.config.interface {
            Interface::Mipi2Lane => 2,
            Interface::Dvp => 1,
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

impl<I: I2c> Ov5640<I> {
    /// Reads the 16-bit product ID (`0x300A`/`0x300B`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x5640`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`SYSTEM_CTRL0 = 0x82`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SYSTEM_CTRL0, reg::SYS_SW_RESET)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures interface (MIPI/DVP), writes the mode table, selects pixel
    /// format, switches AEC/AGC to manual for deterministic `CameraControl`, applies flips, and
    /// leaves the sensor in software standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.apply_interface()?;
        self.write_table(mode.regs())?;
        self.mode = mode.info();
        self.vts = self.mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.set_pixel_format(self.config.pixel_format)?;
        self.write_reg(reg::AEC_PK_MANUAL, 0x03)?; // Manual exposure + manual gain
        self.apply_flips()?;
        self.write_reg(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied register table verbatim, applies `mode`
    /// metadata & flips, and leaves the sensor in standby.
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
        self.gain_code = AGAIN_MIN;
        self.apply_flips()?;
        self.write_reg(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Configures output pixel format (`RGB565`, `YUV422`, `RAW8`, `JPEG`).
    pub fn set_pixel_format(&mut self, format: PixelFormat) -> Result<()> {
        let (fmt00, isp_mux) = format.format_regs();
        self.write_reg(reg::FORMAT_CONTROL00, fmt00)?;
        self.write_reg(reg::ISP_FORMAT_MUX, isp_mux)?;
        self.config.pixel_format = format;
        Ok(())
    }

    /// Sets JPEG quantization scale (`4..=63`, `0x4407`).
    pub fn set_jpeg_quality(&mut self, qs: u8) -> Result<()> {
        if !(JPEG_QS_MIN..=JPEG_QS_MAX).contains(&qs) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::JPEG_QS, qs)
    }

    /// Starts streaming (`SYSTEM_CTRL0 = 0x02`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::SYSTEM_CTRL0, reg::SYS_STREAM_ON)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops streaming into software standby (`SYSTEM_CTRL0 = 0x42`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16(reg::TIMING_VTS_HI, clamped)?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_exposure_regs(exp)?;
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
        self.write_exposure_regs(clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets exposure in microseconds, strictly capped to fit inside the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin, returning whole lines
    /// written.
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

    /// Sets 10-bit linear gain code (`0x0010..=0x03FF`, clamped).
    pub fn set_gain_code(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::REAL_GAIN_HI, ((clamped >> 8) & 0x03) as u8)?;
        self.write_reg(reg::REAL_GAIN_LO, (clamped & 0xFF) as u8)?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning the 10-bit code written.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code(gain_q8_to_code(gain_q8))
    }

    /// Sets horizontal mirror (`TIMING_TC_REG21` `0x3821`).
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::TIMING_TC_REG21, self.tc21_value())
    }

    /// Sets vertical flip (`TIMING_TC_REG20` `0x3820`).
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::TIMING_TC_REG20, self.tc20_value())
    }

    /// Enables or disables a built-in test pattern (`PRE_ISP_TEST_SET1` `0x503D`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::PRE_ISP_TEST_SET1, pattern as u8)?;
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

    fn write_u16(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_register, hi)?;
        self.write_reg(hi_register + 1, lo)
    }

    fn write_exposure_regs(&mut self, lines: u16) -> Result<()> {
        let [b0, b1, b2] = pack_exposure_lines(lines);
        self.write_reg(reg::EXPOSURE_HI, b0)?;
        self.write_reg(reg::EXPOSURE_MID, b1)?;
        self.write_reg(reg::EXPOSURE_LO, b2)
    }

    fn apply_interface(&mut self) -> Result<()> {
        match self.config.interface {
            Interface::Mipi2Lane => {
                self.write_reg(reg::IO_MIPI_CTRL00, 0x45)?;
                self.write_reg(reg::PAD_OUTPUT_EN01, 0x00)?;
                self.write_reg(reg::PAD_OUTPUT_EN02, 0x00)?;
                self.write_reg(reg::MIPI_CTRL00, 0x04)
            }
            Interface::Dvp => {
                self.write_reg(reg::IO_MIPI_CTRL00, 0x58)?;
                self.write_reg(reg::PAD_OUTPUT_EN01, 0xFF)?;
                self.write_reg(reg::PAD_OUTPUT_EN02, 0xFF)
            }
        }
    }

    fn apply_flips(&mut self) -> Result<()> {
        self.write_reg(reg::TIMING_TC_REG20, self.tc20_value())?;
        self.write_reg(reg::TIMING_TC_REG21, self.tc21_value())
    }

    fn write_table(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        Ok(())
    }
}

impl<I: I2c> CameraControl for Ov5640<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov5640::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov5640::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov5640::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov5640::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov5640::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov5640::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov5640::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov5640<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov5640::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov5640::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov5640::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov5640<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov5640::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov5640::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov5640<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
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
        self.write_reg_async(reg::SYSTEM_CTRL0, reg::SYS_SW_RESET)
            .await?;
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
        self.apply_interface_async().await?;
        self.write_table_async(mode.regs()).await?;
        self.mode = mode.info();
        self.vts = self.mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.set_pixel_format_async(self.config.pixel_format)
            .await?;
        self.write_reg_async(reg::AEC_PK_MANUAL, 0x03).await?;
        self.apply_flips_async().await?;
        self.write_reg_async(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)
            .await?;
        self.configured = true;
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
        self.write_table_async(table).await?;
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.apply_flips_async().await?;
        self.write_reg_async(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)
            .await?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: PixelFormat) -> Result<()> {
        let (fmt00, isp_mux) = format.format_regs();
        self.write_reg_async(reg::FORMAT_CONTROL00, fmt00).await?;
        self.write_reg_async(reg::ISP_FORMAT_MUX, isp_mux).await?;
        self.config.pixel_format = format;
        Ok(())
    }

    /// Async twin of [`set_jpeg_quality`](Self::set_jpeg_quality).
    pub async fn set_jpeg_quality_async(&mut self, qs: u8) -> Result<()> {
        if !(JPEG_QS_MIN..=JPEG_QS_MAX).contains(&qs) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::JPEG_QS, qs).await
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SYSTEM_CTRL0, reg::SYS_STREAM_ON)
            .await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SYSTEM_CTRL0, reg::SYS_STANDBY)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_async(reg::TIMING_VTS_HI, clamped).await?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_exposure_regs_async(exp).await?;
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
        self.write_exposure_regs_async(clamped).await?;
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

    /// Async twin of [`set_gain_code`](Self::set_gain_code).
    pub async fn set_gain_code_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg_async(reg::REAL_GAIN_HI, ((clamped >> 8) & 0x03) as u8)
            .await?;
        self.write_reg_async(reg::REAL_GAIN_LO, (clamped & 0xFF) as u8)
            .await?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code_async(gain_q8_to_code(gain_q8)).await
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::TIMING_TC_REG21, self.tc21_value())
            .await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::TIMING_TC_REG20, self.tc20_value())
            .await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::PRE_ISP_TEST_SET1, pattern as u8)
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

    async fn write_u16_async(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_register, hi).await?;
        self.write_reg_async(hi_register + 1, lo).await
    }

    async fn write_exposure_regs_async(&mut self, lines: u16) -> Result<()> {
        let [b0, b1, b2] = pack_exposure_lines(lines);
        self.write_reg_async(reg::EXPOSURE_HI, b0).await?;
        self.write_reg_async(reg::EXPOSURE_MID, b1).await?;
        self.write_reg_async(reg::EXPOSURE_LO, b2).await
    }

    async fn apply_interface_async(&mut self) -> Result<()> {
        match self.config.interface {
            Interface::Mipi2Lane => {
                self.write_reg_async(reg::IO_MIPI_CTRL00, 0x45).await?;
                self.write_reg_async(reg::PAD_OUTPUT_EN01, 0x00).await?;
                self.write_reg_async(reg::PAD_OUTPUT_EN02, 0x00).await?;
                self.write_reg_async(reg::MIPI_CTRL00, 0x04).await
            }
            Interface::Dvp => {
                self.write_reg_async(reg::IO_MIPI_CTRL00, 0x58).await?;
                self.write_reg_async(reg::PAD_OUTPUT_EN01, 0xFF).await?;
                self.write_reg_async(reg::PAD_OUTPUT_EN02, 0xFF).await
            }
        }
    }

    async fn apply_flips_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::TIMING_TC_REG20, self.tc20_value())
            .await?;
        self.write_reg_async(reg::TIMING_TC_REG21, self.tc21_value())
            .await
    }

    async fn write_table_async(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov5640<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov5640::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov5640::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov5640::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov5640::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov5640::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov5640::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov5640::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov5640<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov5640::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov5640::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov5640::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov5640<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov5640::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov5640::set_vts_async(self, vts).await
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
    fn mode_fps_exposure_and_gain_math_are_exact_integer() {
        let qvga = Mode::Qvga320x240.info();
        assert_eq!((qvga.width, qvga.height), (320, 240));
        assert_eq!(qvga.frame_rate_hz_x10(qvga.default_vts), 600); // 60.0 fps
        assert_eq!(Mode::Qvga320x240.regs().len(), MODE_QVGA_REGS.len());
        assert_eq!(PixelFormat::Uyvy.format_regs(), (0x32, 0x00));

        let vga = Mode::Vga640x480.info();
        assert_eq!(vga.frame_rate_hz_x10(vga.default_vts), 600); // 60.0 fps
        assert_eq!(vga.max_fps_x10(), 643); // 64.3 fps at min VTS 504

        let hd = Mode::Hd720p.info();
        assert_eq!(hd.max_fps_x10(), 600); // 60.0 fps
        assert_eq!(hd.vts_for_fps_x10(300), Some(1_480)); // 30.0 fps
        assert_eq!(hd.frame_rate_hz_x10(1_480), 300);

        let fhd = Mode::Fhd1080p.info();
        assert_eq!(fhd.max_fps_x10(), 300); // 30.0 fps exact
        assert_eq!(fhd.vts_for_fps_x10(0), None);

        // 1080p: 1 line = 2500 / 84 MHz = 29.762 us; 168 lines = 5000 us EXACT!
        assert_eq!(fhd.lines_to_exposure_us(168), 5_000);
        assert_eq!(fhd.exposure_us_to_lines(5_000), 168);
        assert_eq!(unpack_exposure_lines(pack_exposure_lines(736)), 736);

        assert_eq!(gain_q8_to_code(256), 0x0010);
        assert_eq!(gain_q8_to_code(1_024), 0x0040);
        assert_eq!(gain_q8_to_code(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_code(u16::MAX), AGAIN_MAX);
    }

    #[test]
    fn budget_capped_exposure_respects_guard_and_hw_margin() {
        for mode in [
            Mode::Qvga320x240,
            Mode::Vga640x480,
            Mode::Hd720p,
            Mode::Fhd1080p,
        ] {
            let info = mode.info();
            let frame_us = info.frame_period_us(info.default_vts);
            assert!(frame_us > 16_000);

            let max_us = info.max_exposure_us(info.default_vts, 500);
            assert!(max_us <= frame_us - 500);
            assert!(max_us >= frame_us - 600);

            let lines_no_guard = info.budget_capped_exposure_lines(info.default_vts, u32::MAX, 0);
            assert_eq!(lines_no_guard, info.default_vts - EXPOSURE_MARGIN);

            let lines_guarded =
                info.budget_capped_exposure_lines(info.default_vts, u32::MAX, 1_000);
            assert!(info.lines_to_exposure_us(lines_guarded) <= frame_us - 1_000);

            assert_eq!(
                info.budget_capped_exposure_lines(info.default_vts, 5_000, frame_us + 200),
                EXPOSURE_MIN
            );
            let small = info.budget_capped_exposure_lines(info.default_vts, 4_000, 500);
            assert_eq!(small, info.exposure_us_to_lines(4_000));
        }
    }
}
