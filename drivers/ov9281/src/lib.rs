//! Generic, board-agnostic OmniVision OV9281 / OV9282 1 MP monochrome global-shutter 2-lane
//! MIPI-CSI CMOS image sensor driver over I2C / SCCB (`0x60` / `0x10`, 16-bit big-endian
//! register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports three high-FPS global-shutter modes (`1280x800` @ 120 FPS, `1280x720` @ 120 FPS, and
//! 2x2-binned `640x400` @ 218 FPS) in both `RAW10` and `RAW8` MIPI CSI-2 formats, hardware strobe
//! output control (`0x3006`, `0x3920`, `0x3925..=0x3928`), `FSIN` external hardware trigger mode
//! (`0x3006`, `0x302C`, `0x302F`, `0x3030`, `0x303F`, `0x3823`, `0x4F00`), live register
//! readbacks, and caller-supplied board-specific initialization tables via
//! [`Ov9281::init_with_table`]. All exposure, VTS, frame-rate, and Q8.8 analog-gain conversions
//! use pure 32-bit chunked integer arithmetic with zero floating-point codegen, zero 64-bit
//! division runtime helpers (`__udivdi3`), and zero steady-state heap allocations. Implements
//! [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, chip ID (`0x300A`/`0x300B` = `0x9281`), 24 MHz XCLK / 2-lane 800 Mbps
//! MIPI mode tables (`1280x800`, `1280x720`, `640x400`), `RAW10`/`RAW8` format registers
//! (`0x030D`/`0x3662`), 20-bit exposure packing (`0x3500..=0x3502` with 4 fractional sub-line
//! bits), linear `1/16x` analog gain (`0x3509`, `0x10..=0xFF`), horizontal/vertical flips
//! (`0x3820`/`0x3821`), group hold (`0x3208`), strobe and `FSIN` trigger controls, and
//! test-pattern control (`0x5E00`) are transcribed from Linux v6.12 `drivers/media/i2c/ov9282.c`
//! and the OmniVision OV9281 / OV9282 datasheet.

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

/// Default 7-bit I2C / SCCB address (`SID` low).
pub const DEFAULT_ADDRESS: u8 = 0x60;
/// Alternate 7-bit I2C / SCCB address (`SID` high).
pub const ALT_ADDRESS: u8 = 0x10;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x300A` = `0x92`, `CHIP_ID_LO` `0x300B` = `0x81`),
/// shared by OV9281 and OV9282 silicon.
pub const CHIP_ID: u16 = 0x9281;

/// Full pixel array width (1280).
pub const ARRAY_WIDTH: u16 = 1280;
/// Full pixel array height (800).
pub const ARRAY_HEIGHT: u16 = 800;

/// Nominal 2-lane MIPI pixel clock in Hz (Linux `ov9282.c`: `OV9282_PIXEL_RATE = 160_000_000`).
pub const PIXEL_RATE_HZ: u32 = 160_000_000;
/// Standard horizontal timing register value (`0x02D8` = 728; dual-pixel readout = 1456 px/line).
pub const DEFAULT_HTS_REG: u16 = 0x02D8;
/// Effective pixel clocks per line (`2 * DEFAULT_HTS_REG = 1456`).
pub const DEFAULT_HTS_PX: u16 = 1_456;

/// Maximum 15-bit vertical total size (`VTS`, `0x380E`/`0x380F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum whole-line exposure.
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure in whole lines (Linux `ov9282.c`: `25`).
pub const EXPOSURE_MARGIN: u16 = 25;

/// Minimum linear analog gain register code (`0x10` = `1.0x`).
pub const AGAIN_MIN: u8 = 0x10;
/// Maximum linear analog gain register code (`0xFF` = `15.9375x`).
pub const AGAIN_MAX: u8 = 0xFF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 5;

/// `TIMING_FORMAT1` (`0x3820`) vertical flip bit (`bit 2`).
const VFLIP_BIT: u8 = 0x04;
/// `TIMING_FORMAT2` (`0x3821`) horizontal mirror bit (`bit 2`).
const HFLIP_BIT: u8 = 0x04;

/// `GROUP_HOLD` (`0x3208`) opcodes.
const GROUP_HOLD_START: u8 = 0x00;
const GROUP_HOLD_END: u8 = 0x10;
const GROUP_HOLD_LAUNCH: u8 = 0xA0;

/// `SC_CTRL_06` (`0x3006`) default free-running value (`VSYNC` output active).
const SC_CTRL_06_FREE_RUN: u8 = 0x04;
/// `SC_CTRL_06` (`0x3006`) hardware `STROBE` pad output-enable bit (`bit 3`).
const SC_CTRL_06_STROBE_EN: u8 = 0x08;

/// `LP_CTRL` (`0x3030`) default free-running value.
const LP_CTRL_FREE_RUN: u8 = 0x10;
/// `LP_CTRL` (`0x3030`) external `FSIN` wake-up enable (`r_fsin_wake_up_en`).
const LP_CTRL_FSIN_WAKEUP: u8 = 0x04;

/// `TIMING_EXT_VSYNC` (`0x3823`) external VSYNC synchronization enable (`ext_vs_en`).
const TIMING_EXT_VSYNC_EN: u8 = 0x30;

/// Default 32-bit hardware strobe frame span (`0x3925..=0x3928` = `0x0000_001A`).
pub const DEFAULT_STROBE_FRAME_SPAN: u32 = 0x0000_001A;

/// OmniVision OV9281 / OV9282 16-bit register map (Linux v6.12 `drivers/media/i2c/ov9282.c` and
/// OV9281 datasheet).
pub mod reg {
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// PLL2 bit-depth / clock control (`0x50` = RAW10, `0x60` = RAW8).
    pub const PLL_CTRL_0D: u16 = 0x030D;
    /// Pad direction and strobe / `FSIN` output control (`bit 3` = strobe pad enable).
    pub const SC_CTRL_06: u16 = 0x3006;
    /// Chip ID high byte (`0x92`).
    pub const CHIP_ID_HI: u16 = 0x300A;
    /// Chip ID low byte (`0x81`).
    pub const CHIP_ID_LO: u16 = 0x300B;
    /// Low-power external-trigger sleep period high byte.
    pub const LP_SLEEP_HI: u16 = 0x302C;
    /// Low-power external-trigger sleep period low byte.
    pub const LP_SLEEP_LO: u16 = 0x302F;
    /// Low-power control (`0x10` = free-run, `0x04` = `FSIN` wake-up enable).
    pub const LP_CTRL: u16 = 0x3030;
    /// Number of frames output per external `FSIN` trigger pulse (`r_frame_on_num`).
    pub const FRAME_ON_NUM: u16 = 0x303F;
    /// Group parameter hold (`0x00` start, `0x10` end, `0xA0` quick launch).
    pub const GROUP_HOLD: u16 = 0x3208;
    /// Exposure high byte (bits `[3:0]` = `raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3500;
    /// Exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3501;
    /// Exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3502;
    /// Linear analog gain (`0x10` = `1.0x` .. `0xFF` = `15.9375x`).
    pub const AGAIN: u16 = 0x3509;
    /// Analog core format timing register (`0x05` = RAW10, `0x07` = RAW8).
    pub const ANA_CORE_62: u16 = 0x3662;
    /// Array X start address high byte.
    pub const TIMING_X_START_HI: u16 = 0x3800;
    /// Array Y start address high byte.
    pub const TIMING_Y_START_HI: u16 = 0x3802;
    /// Array X end address high byte.
    pub const TIMING_X_END_HI: u16 = 0x3804;
    /// Array Y end address high byte.
    pub const TIMING_Y_END_HI: u16 = 0x3806;
    /// Output width high byte.
    pub const TIMING_X_OUTPUT_SIZE_HI: u16 = 0x3808;
    /// Output height high byte.
    pub const TIMING_Y_OUTPUT_SIZE_HI: u16 = 0x380A;
    /// Horizontal total size (`HTS`) high byte.
    pub const TIMING_HTS_HI: u16 = 0x380C;
    /// Vertical total size (`VTS`) high byte.
    pub const TIMING_VTS_HI: u16 = 0x380E;
    /// ISP X window offset high byte.
    pub const TIMING_ISP_X_WIN_HI: u16 = 0x3810;
    /// ISP Y window offset high byte.
    pub const TIMING_ISP_Y_WIN_HI: u16 = 0x3812;
    /// Horizontal subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_X_INC: u16 = 0x3814;
    /// Vertical subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_Y_INC: u16 = 0x3815;
    /// Vertical flip (`bit 2`) & vertical binning (`bit 0`).
    pub const TIMING_FORMAT1: u16 = 0x3820;
    /// Horizontal mirror (`bit 2`) & horizontal binning (`bit 0`).
    pub const TIMING_FORMAT2: u16 = 0x3821;
    /// External VSYNC / `FSIN` timing synchronization control (`0x00` = internal, `0x30` = ext).
    pub const TIMING_EXT_VSYNC: u16 = 0x3823;
    /// PWM / strobe general enable (`0xFF` = enabled, `0x00` = disabled).
    pub const PWM_CTRL_20: u16 = 0x3920;
    /// Hardware strobe pulse duration byte 3 (`strobe_frame_span[31:24]`).
    pub const STROBE_FRAME_SPAN_3: u16 = 0x3925;
    /// Hardware strobe pulse duration byte 2 (`strobe_frame_span[23:16]`).
    pub const STROBE_FRAME_SPAN_2: u16 = 0x3926;
    /// Hardware strobe pulse duration byte 1 (`strobe_frame_span[15:8]`).
    pub const STROBE_FRAME_SPAN_1: u16 = 0x3927;
    /// Hardware strobe pulse duration byte 0 (`strobe_frame_span[7:0]`).
    pub const STROBE_FRAME_SPAN_0: u16 = 0x3928;
    /// Power-saving blanking clock control (`0x00` = normal, `0x01` = external trigger `psv_mode`).
    pub const PSV_CTRL: u16 = 0x4F00;
    /// Built-in test pattern control (`0x00` off, `0x80` bars, `0x81` random, `0x82` squares).
    pub const TEST_PATTERN: u16 = 0x5E00;
}

/// One 16-bit register / 8-bit value pair for initialization and mode tables.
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

/// Common 24 MHz XCLK / 2-lane 800 Mbps MIPI initialization sequence transcribed from Linux v6.12
/// `drivers/media/i2c/ov9282.c` (`common_regs`).
pub const COMMON_INIT_REGS: &[RegVal] = &[
    RegVal::new(0x0302, 0x32),
    RegVal::new(0x030E, 0x02),
    RegVal::new(0x3001, 0x00),
    RegVal::new(0x3004, 0x00),
    RegVal::new(0x3005, 0x00),
    RegVal::new(0x3006, 0x04),
    RegVal::new(0x3011, 0x0A),
    RegVal::new(0x3013, 0x18),
    RegVal::new(0x301C, 0xF0),
    RegVal::new(0x3022, 0x01),
    RegVal::new(0x3030, 0x10),
    RegVal::new(0x3039, 0x32),
    RegVal::new(0x303A, 0x00),
    RegVal::new(0x3503, 0x08),
    RegVal::new(0x3505, 0x8C),
    RegVal::new(0x3507, 0x03),
    RegVal::new(0x3508, 0x00),
    RegVal::new(0x3610, 0x80),
    RegVal::new(0x3611, 0xA0),
    RegVal::new(0x3620, 0x6E),
    RegVal::new(0x3632, 0x56),
    RegVal::new(0x3633, 0x78),
    RegVal::new(0x3666, 0x00),
    RegVal::new(0x366F, 0x5A),
    RegVal::new(0x3680, 0x84),
    RegVal::new(0x3712, 0x80),
    RegVal::new(0x372D, 0x22),
    RegVal::new(0x3731, 0x80),
    RegVal::new(0x3732, 0x30),
    RegVal::new(0x377D, 0x22),
    RegVal::new(0x3788, 0x02),
    RegVal::new(0x3789, 0xA4),
    RegVal::new(0x378A, 0x00),
    RegVal::new(0x378B, 0x4A),
    RegVal::new(0x3799, 0x20),
    RegVal::new(0x3881, 0x42),
    RegVal::new(0x38A8, 0x02),
    RegVal::new(0x38A9, 0x80),
    RegVal::new(0x38B1, 0x00),
    RegVal::new(0x38C4, 0x00),
    RegVal::new(0x38C5, 0xC0),
    RegVal::new(0x38C6, 0x04),
    RegVal::new(0x38C7, 0x80),
    RegVal::new(0x3920, 0xFF),
    RegVal::new(0x4010, 0x40),
    RegVal::new(0x4043, 0x40),
    RegVal::new(0x4307, 0x30),
    RegVal::new(0x4317, 0x00),
    RegVal::new(0x4501, 0x00),
    RegVal::new(0x450A, 0x08),
    RegVal::new(0x4601, 0x04),
    RegVal::new(0x470F, 0x00),
    RegVal::new(0x4F07, 0x00),
    RegVal::new(0x4800, 0x00),
    RegVal::new(0x5000, 0x9F),
    RegVal::new(0x5001, 0x00),
    RegVal::new(0x5E00, 0x00),
    RegVal::new(0x5D00, 0x07),
    RegVal::new(0x5D01, 0x00),
    RegVal::new(0x0101, 0x01),
    RegVal::new(0x1000, 0x03),
    RegVal::new(0x5A08, 0x84),
];

/// Mode register table for full-resolution `1280x800` @ 120 FPS (Linux v6.12 `ov9282.c`).
pub const MODE_1280X800_REGS: &[RegVal] = &[
    RegVal::new(0x3778, 0x00),
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x00),
    RegVal::new(0x3804, 0x05),
    RegVal::new(0x3805, 0x0F),
    RegVal::new(0x3806, 0x03),
    RegVal::new(0x3807, 0x2F),
    RegVal::new(0x3808, 0x05),
    RegVal::new(0x3809, 0x00),
    RegVal::new(0x380A, 0x03),
    RegVal::new(0x380B, 0x20),
    RegVal::new(0x380C, 0x02),
    RegVal::new(0x380D, 0xD8),
    RegVal::new(0x380E, 0x03),
    RegVal::new(0x380F, 0x8E),
    RegVal::new(0x3810, 0x00),
    RegVal::new(0x3811, 0x08),
    RegVal::new(0x3812, 0x00),
    RegVal::new(0x3813, 0x08),
    RegVal::new(0x3814, 0x11),
    RegVal::new(0x3815, 0x11),
    RegVal::new(0x3820, 0x40),
    RegVal::new(0x3821, 0x00),
    RegVal::new(0x4008, 0x02),
    RegVal::new(0x4009, 0x0D),
    RegVal::new(0x4507, 0x00),
    RegVal::new(0x4509, 0x00),
];

/// Mode register table for cropped `1280x720` @ 120 FPS (Linux v6.12 `ov9282.c`).
pub const MODE_1280X720_REGS: &[RegVal] = &[
    RegVal::new(0x3778, 0x00),
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x28),
    RegVal::new(0x3804, 0x05),
    RegVal::new(0x3805, 0x0F),
    RegVal::new(0x3806, 0x03),
    RegVal::new(0x3807, 0x07),
    RegVal::new(0x3808, 0x05),
    RegVal::new(0x3809, 0x00),
    RegVal::new(0x380A, 0x02),
    RegVal::new(0x380B, 0xD0),
    RegVal::new(0x380C, 0x02),
    RegVal::new(0x380D, 0xD8),
    RegVal::new(0x380E, 0x03),
    RegVal::new(0x380F, 0x8E),
    RegVal::new(0x3810, 0x00),
    RegVal::new(0x3811, 0x08),
    RegVal::new(0x3812, 0x00),
    RegVal::new(0x3813, 0x08),
    RegVal::new(0x3814, 0x11),
    RegVal::new(0x3815, 0x11),
    RegVal::new(0x3820, 0x40),
    RegVal::new(0x3821, 0x00),
    RegVal::new(0x4008, 0x02),
    RegVal::new(0x4009, 0x0D),
    RegVal::new(0x4507, 0x00),
    RegVal::new(0x4509, 0x00),
];

/// Mode register table for 2x2-binned `640x400` @ 218 FPS (Linux v6.12 `ov9282.c`).
pub const MODE_640X400_REGS: &[RegVal] = &[
    RegVal::new(0x3778, 0x10),
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x00),
    RegVal::new(0x3804, 0x05),
    RegVal::new(0x3805, 0x0F),
    RegVal::new(0x3806, 0x03),
    RegVal::new(0x3807, 0x2F),
    RegVal::new(0x3808, 0x02),
    RegVal::new(0x3809, 0x80),
    RegVal::new(0x380A, 0x01),
    RegVal::new(0x380B, 0x90),
    RegVal::new(0x380C, 0x02),
    RegVal::new(0x380D, 0xD8),
    RegVal::new(0x380E, 0x01),
    RegVal::new(0x380F, 0xF8),
    RegVal::new(0x3810, 0x00),
    RegVal::new(0x3811, 0x04),
    RegVal::new(0x3812, 0x00),
    RegVal::new(0x3813, 0x04),
    RegVal::new(0x3814, 0x31),
    RegVal::new(0x3815, 0x31),
    RegVal::new(0x3820, 0x60),
    RegVal::new(0x3821, 0x01),
    RegVal::new(0x4008, 0x00),
    RegVal::new(0x4009, 0x05),
    RegVal::new(0x4507, 0x03),
    RegVal::new(0x4509, 0x80),
];

/// Built-in high-FPS global-shutter output modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1280x800` @ 120.8 FPS (2-lane MIPI Y10/Y8).
    #[default]
    Full1280x800,
    /// Vertically centered `1280x720` @ 120.8 FPS (up to 132.4 FPS at min VTS).
    Hd1280x720,
    /// 2x2-binned `640x400` @ 218.0 FPS for high-rate optical flow / VIO.
    Binned640x400,
}

impl Mode {
    /// Returns the mode's timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1280x800 => ModeInfo {
                width: 1280,
                height: 800,
                hts_px: DEFAULT_HTS_PX,
                default_vts: 910,
                min_vts: 910,
                pixel_rate_hz: PIXEL_RATE_HZ,
                format1_base: 0x40,
                format2_base: 0x00,
            },
            Self::Hd1280x720 => ModeInfo {
                width: 1280,
                height: 720,
                hts_px: DEFAULT_HTS_PX,
                default_vts: 910,
                min_vts: 830,
                pixel_rate_hz: PIXEL_RATE_HZ,
                format1_base: 0x40,
                format2_base: 0x00,
            },
            Self::Binned640x400 => ModeInfo {
                width: 640,
                height: 400,
                hts_px: DEFAULT_HTS_PX,
                default_vts: 504,
                min_vts: 504,
                pixel_rate_hz: PIXEL_RATE_HZ,
                format1_base: 0x60,
                format2_base: 0x01,
            },
        }
    }

    /// Returns the built-in Linux `ov9282.c` register table for this mode.
    pub const fn regs(self) -> &'static [RegVal] {
        match self {
            Self::Full1280x800 => MODE_1280X800_REGS,
            Self::Hd1280x720 => MODE_1280X720_REGS,
            Self::Binned640x400 => MODE_640X400_REGS,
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
    /// Effective pixel clocks per horizontal line (`2 * REG_HTS`).
    pub hts_px: u16,
    /// Default vertical total size (`VTS`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// Base `TIMING_FORMAT1` (`0x3820`) value without flip bits.
    pub format1_base: u8,
    /// Base `TIMING_FORMAT2` (`0x3821`) value without mirror bits.
    pub format2_base: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole exposure lines clamped to
    /// `[EXPOSURE_MIN, VTS_MAX]`, using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts_px == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
        let denom = (self.hts_px as u64) * 1_000_000u64;
        let lines = div_u64_by_u16(
            div_u64_by_1_000_000(num.saturating_add(denom / 2)),
            self.hts_px,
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
        let num = (lines as u64) * (self.hts_px as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            // 160_000_000 = 512 * 25 * 12_500 -> exact 32-bit chunked division.
            div_u64_by_u16(div_u64_by_u16(rounded >> 9, 25), 12_500)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `1208` = `120.8 fps`) for `vts`.
    pub const fn frame_rate_hz_x10(self, vts: u16) -> u32 {
        let denom = (self.hts_px as u64) * (vts as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(
            div_u64_by_u16(num.saturating_add(denom / 2), self.hts_px),
            vts,
        );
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
        if fps_x10 == 0 || self.hts_px == 0 {
            return None;
        }
        let denom = (self.hts_px as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), self.hts_px);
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
    /// frame period minus `vblank_guard_us` and the OV9281 `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 25, EXPOSURE_MIN)` and
    /// never stretches frame duration during high-FPS auto-exposure updates.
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
    let full = Mode::Full1280x800.info();
    let binned = Mode::Binned640x400.info();
    assert!(full.frame_period_us(full.default_vts) > 8_000);
    assert!(
        full.max_exposure_us(full.default_vts, 500) <= full.frame_period_us(full.default_vts) - 500
    );
    assert!(
        full.budget_capped_exposure_lines(full.default_vts, u32::MAX, 0)
            <= full.default_vts - EXPOSURE_MARGIN
    );
    assert!(binned.frame_period_us(binned.default_vts) > 4_000);
    assert!(
        binned.max_exposure_us(binned.default_vts, 500)
            <= binned.frame_period_us(binned.default_vts) - 500
    );
};

/// MIPI CSI-2 `RAW10` (`Y10_1X10`, CSI-2 data type `0x2B`) register delta transcribed from
/// Linux v6.12 `drivers/media/i2c/ov9282.c`.
pub const RAW10_FORMAT_REGS: &[RegVal] = &[
    RegVal::new(reg::PLL_CTRL_0D, 0x50),
    RegVal::new(reg::ANA_CORE_62, 0x05),
];

/// MIPI CSI-2 `RAW8` (`Y8_1X8`, CSI-2 data type `0x2A`) register delta transcribed from
/// Linux v6.12 `drivers/media/i2c/ov9282.c`.
pub const RAW8_FORMAT_REGS: &[RegVal] = &[
    RegVal::new(reg::PLL_CTRL_0D, 0x60),
    RegVal::new(reg::ANA_CORE_62, 0x07),
];

/// Monochrome pixel bit depth on the 2-lane MIPI CSI-2 bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RawFormat {
    /// 10-bit monochrome `Y10` packed (MIPI CSI-2 data type `0x2B`, `0x030D = 0x50`).
    #[default]
    Raw10,
    /// 8-bit monochrome `Y8` (MIPI CSI-2 data type `0x2A`, `0x030D = 0x60`).
    Raw8,
}

impl RawFormat {
    /// Bits per pixel (`10` for `Raw10`, `8` for `Raw8`).
    pub const fn bits_per_pixel(self) -> u8 {
        match self {
            Self::Raw10 => 10,
            Self::Raw8 => 8,
        }
    }

    /// MIPI CSI-2 long-packet data type identifier (`0x2B` for `RAW10`, `0x2A` for `RAW8`).
    pub const fn csi2_data_type(self) -> u8 {
        match self {
            Self::Raw10 => 0x2B,
            Self::Raw8 => 0x2A,
        }
    }

    /// Returns the `PLL_CTRL_0D` / `ANA_CORE_62` register pair selecting this pixel format.
    pub const fn regs(self) -> &'static [RegVal] {
        match self {
            Self::Raw10 => RAW10_FORMAT_REGS,
            Self::Raw8 => RAW8_FORMAT_REGS,
        }
    }
}

/// Hardware strobe output configuration (`SC_CTRL_06`, `PWM_CTRL_20`, `STROBE_FRAME_SPAN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StrobeConfig {
    /// Enables the `STROBE` output pin (`0x3006` bit 3 and `0x3920 = 0xFF`).
    pub enabled: bool,
    /// 32-bit `strobe_frame_span` pulse duration (`0x3925..=0x3928`).
    pub frame_span: u32,
}

impl Default for StrobeConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl StrobeConfig {
    /// Strobe output disabled with default frame span (`0x0000_001A`).
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            frame_span: DEFAULT_STROBE_FRAME_SPAN,
        }
    }

    /// Strobe output enabled with caller-specified 32-bit `frame_span`.
    pub const fn enabled(frame_span: u32) -> Self {
        Self {
            enabled: true,
            frame_span,
        }
    }
}

/// Frame acquisition trigger mode (free-running vs external `FSIN` hardware trigger).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// Internal free-running frame timing.
    #[default]
    FreeRunning,
    /// External hardware trigger on the `FSIN` input pin.
    ExternalFsin {
        /// Number of frames captured per `FSIN` pulse (`1..=255`).
        frames_per_trigger: u8,
        /// Enables external VSYNC timing lock (`0x3823 = 0x30`) when `true`.
        ext_vsync_sync: bool,
    },
}

/// Built-in test pattern modes (`reg::TEST_PATTERN`, `0x5E00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled = 0x00,
    /// 8-bar vertical grayscale pattern.
    Bars = 0x80,
    /// Pseudo-random noise pattern.
    Random = 0x81,
    /// Square checkerboard pattern.
    Squares = 0x82,
    /// Solid black image.
    Black = 0x83,
}

/// Static sensor configuration for [`Ov9281::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (`0x60` or `0x10`).
    pub address: u8,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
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

/// Encodes whole exposure `lines` into the 3-byte `0x3500..=0x3502` register burst
/// (`raw = lines << 4`, 4 fractional sub-line bits zeroed).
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

/// Converts a Q8.8 gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into a linear `1/16x` OV9281
/// `AGAIN` (`0x3509`) code clamped to `[AGAIN_MIN, AGAIN_MAX]` (`0x10..=0xFF`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u8 {
    let code = ((gain_q8 as u32) + 8) >> 4;
    if code < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if code > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        code as u8
    }
}

/// Converts an OV9281 `AGAIN` register code (`0x10..=0xFF`) back to Q8.8 multiplier (`code * 16`).
pub const fn gain_code_to_q8(code: u8) -> u16 {
    (code as u16) << 4
}

/// Generic OmniVision OV9281 / OV9282 monochrome global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Ov9281<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    raw_format: RawFormat,
    vts: u16,
    exposure_lines: u16,
    gain_code: u8,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
    strobe: StrobeConfig,
    trigger: TriggerMode,
}

impl<I> Ov9281<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1280x800.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            raw_format: RawFormat::Raw10,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts.saturating_sub(EXPOSURE_MARGIN),
            gain_code: AGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
            strobe: StrobeConfig::disabled(),
            trigger: TriggerMode::FreeRunning,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x60`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1280x800.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            raw_format: RawFormat::Raw10,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_code: AGAIN_MIN,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
            strobe: StrobeConfig::disabled(),
            trigger: TriggerMode::FreeRunning,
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

    /// Returns the active MIPI CSI-2 [`RawFormat`].
    pub const fn raw_format(&self) -> RawFormat {
        self.raw_format
    }

    /// Returns the active hardware [`StrobeConfig`].
    pub const fn strobe_config(&self) -> StrobeConfig {
        self.strobe
    }

    /// Returns the active [`TriggerMode`].
    pub const fn trigger_mode(&self) -> TriggerMode {
        self.trigger
    }

    /// Returns the current vertical total size (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current linear `AGAIN` register code (`0x10..=0xFF`).
    pub const fn gain_code(&self) -> u8 {
        self.gain_code
    }

    /// Returns whether MIPI streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active [`TestPattern`].
    pub const fn test_pattern(&self) -> TestPattern {
        self.test_pattern
    }

    /// Pure-integer active frame period in microseconds for the current `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts)
    }

    /// Maximum safe exposure in microseconds inside the active `VTS` frame period minus
    /// `vblank_guard_us` and `EXPOSURE_MARGIN`.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts, vblank_guard_us)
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

    fn format1_value(&self) -> u8 {
        if self.vflip {
            self.mode.format1_base | VFLIP_BIT
        } else {
            self.mode.format1_base & !VFLIP_BIT
        }
    }

    fn format2_value(&self) -> u8 {
        if self.hflip {
            self.mode.format2_base | HFLIP_BIT
        } else {
            self.mode.format2_base & !HFLIP_BIT
        }
    }

    const fn sc_ctrl_06_value(&self) -> u8 {
        let base = match self.trigger {
            TriggerMode::FreeRunning => SC_CTRL_06_FREE_RUN,
            TriggerMode::ExternalFsin { .. } => 0x00,
        };
        if self.strobe.enabled {
            base | SC_CTRL_06_STROBE_EN
        } else {
            base
        }
    }
}

impl<I> SensorTimingInfo for Ov9281<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_HZ => (24_000_000, 40, 3, 2),
            rate => (rate, 1, 1, 1),
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: self.mode.hts_px,
            vts: self.vts,
            active_height: self.mode.height,
            bpp: self.raw_format.bits_per_pixel(),
            lanes: 2,
        }
    }
}

impl<I: I2c> Ov9281<I> {
    /// Reads the 16-bit product ID (`0x300A`/`0x300B`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x9281`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x0103 = 0x01`) and waits 5 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes the sensor, soft-resets, writes [`COMMON_INIT_REGS`] + the built-in `mode` register
    /// table + [`RawFormat::Raw10`], applies flips/default VTS, and leaves the sensor in standby
    /// ready for [`stream_on`](Self::stream_on).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.configure_mode_with_format(mode, RawFormat::Raw10, delay)
    }

    /// Probes the sensor, soft-resets, writes [`COMMON_INIT_REGS`] + `mode.regs()` +
    /// `format.regs()`, applies flips/default VTS, and leaves the sensor in standby.
    pub fn configure_mode_with_format<D: DelayNs>(
        &mut self,
        mode: Mode,
        format: RawFormat,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_table(COMMON_INIT_REGS)?;
        self.write_table(mode.regs())?;
        self.write_table(format.regs())?;
        self.mode = mode.info();
        self.raw_format = format;
        self.vts = self.mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
        self.apply_flips()?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Switches between [`RawFormat::Raw10`] and [`RawFormat::Raw8`] (`0x030D`/`0x3662`).
    pub fn set_raw_format(&mut self, format: RawFormat) -> Result<()> {
        self.write_table(format.regs())?;
        self.raw_format = format;
        Ok(())
    }

    /// Probes the sensor, soft-resets, replays a caller-supplied register table verbatim, applies
    /// `mode` metadata & flips, and leaves the sensor in standby.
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
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
        self.apply_flips()?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`MODE_SELECT = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming (`MODE_SELECT = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x00)?;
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

    /// Adjusts `VTS` for target `fps_x10` (`Hz * 10`, e.g. `1200` = `120.0 fps`), returning achieved
    /// frame rate in tenths of a hertz. Returns `INVALID_ARGUMENT` if `fps_x10 == 0`.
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

    /// Sets exposure in microseconds strictly capped inside the active `vts` frame period minus
    /// `vblank_guard_us` and `EXPOSURE_MARGIN` so auto-exposure never slows down high-FPS modes.
    /// Returns the programmed exposure in whole lines without mutating `vts`.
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

    /// Sets linear analog gain register code (`0x10..=0xFF`, clamped).
    pub fn set_gain_code(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::AGAIN, clamped)?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning the register code written.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = self.set_gain_code(gain_q8_to_code(gain_q8))?;
        Ok(code as u16)
    }

    /// Atomically updates exposure and gain on the next frame boundary via `GROUP_HOLD` (`0x3208`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_code: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)?;
        self.write_exposure_regs(exp)?;
        self.write_reg(reg::AGAIN, gain)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_END)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Sets horizontal mirror (`TIMING_FORMAT2` bit 2).
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::TIMING_FORMAT2, self.format2_value())
    }

    /// Sets vertical flip (`TIMING_FORMAT1` bit 2).
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::TIMING_FORMAT1, self.format1_value())
    }

    /// Enables or disables a built-in test pattern (`0x5E00`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN, pattern as u8)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Configures the hardware strobe output (`STROBE_FRAME_SPAN`, `PWM_CTRL_20`, and `SC_CTRL_06`).
    pub fn set_strobe(&mut self, config: StrobeConfig) -> Result<()> {
        let [b3, b2, b1, b0] = config.frame_span.to_be_bytes();
        self.write_reg(reg::STROBE_FRAME_SPAN_3, b3)?;
        self.write_reg(reg::STROBE_FRAME_SPAN_2, b2)?;
        self.write_reg(reg::STROBE_FRAME_SPAN_1, b1)?;
        self.write_reg(reg::STROBE_FRAME_SPAN_0, b0)?;
        self.write_reg(reg::PWM_CTRL_20, if config.enabled { 0xFF } else { 0x00 })?;
        let prev = self.strobe;
        self.strobe = config;
        if let Err(err) = self.write_reg(reg::SC_CTRL_06, self.sc_ctrl_06_value()) {
            self.strobe = prev;
            return Err(err);
        }
        Ok(())
    }

    /// Disables the hardware strobe output pin (`SC_CTRL_06` bit 3 and `PWM_CTRL_20 = 0x00`).
    pub fn disable_strobe(&mut self) -> Result<()> {
        self.set_strobe(StrobeConfig::disabled())
    }

    /// Switches between [`TriggerMode::FreeRunning`] and [`TriggerMode::ExternalFsin`].
    ///
    /// Returns `INVALID_ARGUMENT` if `ExternalFsin { frames_per_trigger: 0, .. }` is requested.
    /// Entering external trigger mode places the sensor in software standby (`MODE_SELECT = 0x00`)
    /// so it arms cleanly on incoming `FSIN` pulses.
    pub fn set_trigger_mode(&mut self, mode: TriggerMode) -> Result<()> {
        match mode {
            TriggerMode::FreeRunning => {
                self.write_reg(reg::PSV_CTRL, 0x00)?;
                self.write_reg(reg::LP_CTRL, LP_CTRL_FREE_RUN)?;
                self.write_reg(reg::TIMING_EXT_VSYNC, 0x00)?;
                let prev = self.trigger;
                self.trigger = mode;
                if let Err(err) = self.write_reg(reg::SC_CTRL_06, self.sc_ctrl_06_value()) {
                    self.trigger = prev;
                    return Err(err);
                }
                Ok(())
            }
            TriggerMode::ExternalFsin {
                frames_per_trigger,
                ext_vsync_sync,
            } => {
                if frames_per_trigger == 0 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                self.write_reg(reg::PSV_CTRL, 0x01)?;
                self.write_reg(reg::LP_CTRL, LP_CTRL_FSIN_WAKEUP)?;
                self.write_reg(reg::FRAME_ON_NUM, frames_per_trigger)?;
                self.write_reg(reg::LP_SLEEP_HI, 0x00)?;
                self.write_reg(reg::LP_SLEEP_LO, 0x7F)?;
                self.write_reg(
                    reg::TIMING_EXT_VSYNC,
                    if ext_vsync_sync {
                        TIMING_EXT_VSYNC_EN
                    } else {
                        0x00
                    },
                )?;
                let prev = self.trigger;
                self.trigger = mode;
                if let Err(err) = self.write_reg(reg::SC_CTRL_06, self.sc_ctrl_06_value()) {
                    self.trigger = prev;
                    return Err(err);
                }
                self.write_reg(reg::MODE_SELECT, 0x00)?;
                self.streaming = false;
                Ok(())
            }
        }
    }

    /// Reads the live 15-bit vertical total size (`VTS`, `0x380E`/`0x380F`) from sensor registers.
    pub fn read_vts(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::TIMING_VTS_HI)?;
        let lo = self.read_reg(reg::TIMING_VTS_HI + 1)?;
        Ok(u16::from_be_bytes([hi, lo]) & VTS_MAX)
    }

    /// Reads the live whole-line exposure from `0x3500..=0x3502`.
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        let b0 = self.read_reg(reg::EXPOSURE_HI)?;
        let b1 = self.read_reg(reg::EXPOSURE_MID)?;
        let b2 = self.read_reg(reg::EXPOSURE_LO)?;
        Ok(unpack_exposure_lines([b0, b1, b2]))
    }

    /// Reads the live exposure from `0x3500..=0x3502` and converts it to microseconds for the
    /// active [`ModeInfo`].
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        let lines = self.read_exposure_lines()?;
        Ok(self.mode.lines_to_exposure_us(lines))
    }

    /// Reads the live linear analog gain code from `AGAIN` (`0x3509`).
    pub fn read_gain_code(&mut self) -> Result<u8> {
        self.read_reg(reg::AGAIN)
    }

    /// Reads the live analog gain from `AGAIN` (`0x3509`) as a Q8.8 multiplier (`256` = `1.0x`).
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        Ok(gain_code_to_q8(self.read_gain_code()?))
    }

    /// Reads the live `(hflip, vflip)` flags from `TIMING_FORMAT2` (`0x3821`) and `TIMING_FORMAT1`
    /// (`0x3820`).
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        let fmt1 = self.read_reg(reg::TIMING_FORMAT1)?;
        let fmt2 = self.read_reg(reg::TIMING_FORMAT2)?;
        Ok(((fmt2 & HFLIP_BIT) != 0, (fmt1 & VFLIP_BIT) != 0))
    }

    /// Reads the live 32-bit `strobe_frame_span` from `0x3925..=0x3928`.
    pub fn read_strobe_frame_span(&mut self) -> Result<u32> {
        let b3 = self.read_reg(reg::STROBE_FRAME_SPAN_3)?;
        let b2 = self.read_reg(reg::STROBE_FRAME_SPAN_2)?;
        let b1 = self.read_reg(reg::STROBE_FRAME_SPAN_1)?;
        let b0 = self.read_reg(reg::STROBE_FRAME_SPAN_0)?;
        Ok(u32::from_be_bytes([b3, b2, b1, b0]))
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

    fn apply_flips(&mut self) -> Result<()> {
        self.write_reg(reg::TIMING_FORMAT1, self.format1_value())?;
        self.write_reg(reg::TIMING_FORMAT2, self.format2_value())
    }

    fn write_table(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        Ok(())
    }
}

impl<I: I2c> CameraControl for Ov9281<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov9281::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov9281::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9281::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9281::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9281::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov9281::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov9281::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov9281<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov9281::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov9281::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9281::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov9281<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov9281::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov9281::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov9281<I> {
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
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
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
        self.configure_mode_with_format_async(mode, RawFormat::Raw10, delay)
            .await
    }

    /// Async twin of [`configure_mode_with_format`](Self::configure_mode_with_format).
    pub async fn configure_mode_with_format_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        format: RawFormat,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_table_async(COMMON_INIT_REGS).await?;
        self.write_table_async(mode.regs()).await?;
        self.write_table_async(format.regs()).await?;
        self.mode = mode.info();
        self.raw_format = format;
        self.vts = self.mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
        self.apply_flips_async().await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_raw_format`](Self::set_raw_format).
    pub async fn set_raw_format_async(&mut self, format: RawFormat) -> Result<()> {
        self.write_table_async(format.regs()).await?;
        self.raw_format = format;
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
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
        self.apply_flips_async().await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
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
    pub async fn set_gain_code_async(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg_async(reg::AGAIN, clamped).await?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = self.set_gain_code_async(gain_q8_to_code(gain_q8)).await?;
        Ok(code as u16)
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_code: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
            .await?;
        self.write_exposure_regs_async(exp).await?;
        self.write_reg_async(reg::AGAIN, gain).await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_END)
            .await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
            .await?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::TIMING_FORMAT2, self.format2_value())
            .await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::TIMING_FORMAT1, self.format1_value())
            .await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::TEST_PATTERN, pattern as u8)
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`set_strobe`](Self::set_strobe).
    pub async fn set_strobe_async(&mut self, config: StrobeConfig) -> Result<()> {
        let [b3, b2, b1, b0] = config.frame_span.to_be_bytes();
        self.write_reg_async(reg::STROBE_FRAME_SPAN_3, b3).await?;
        self.write_reg_async(reg::STROBE_FRAME_SPAN_2, b2).await?;
        self.write_reg_async(reg::STROBE_FRAME_SPAN_1, b1).await?;
        self.write_reg_async(reg::STROBE_FRAME_SPAN_0, b0).await?;
        self.write_reg_async(reg::PWM_CTRL_20, if config.enabled { 0xFF } else { 0x00 })
            .await?;
        let prev = self.strobe;
        self.strobe = config;
        if let Err(err) = self
            .write_reg_async(reg::SC_CTRL_06, self.sc_ctrl_06_value())
            .await
        {
            self.strobe = prev;
            return Err(err);
        }
        Ok(())
    }

    /// Async twin of [`disable_strobe`](Self::disable_strobe).
    pub async fn disable_strobe_async(&mut self) -> Result<()> {
        self.set_strobe_async(StrobeConfig::disabled()).await
    }

    /// Async twin of [`set_trigger_mode`](Self::set_trigger_mode).
    pub async fn set_trigger_mode_async(&mut self, mode: TriggerMode) -> Result<()> {
        match mode {
            TriggerMode::FreeRunning => {
                self.write_reg_async(reg::PSV_CTRL, 0x00).await?;
                self.write_reg_async(reg::LP_CTRL, LP_CTRL_FREE_RUN).await?;
                self.write_reg_async(reg::TIMING_EXT_VSYNC, 0x00).await?;
                let prev = self.trigger;
                self.trigger = mode;
                if let Err(err) = self
                    .write_reg_async(reg::SC_CTRL_06, self.sc_ctrl_06_value())
                    .await
                {
                    self.trigger = prev;
                    return Err(err);
                }
                Ok(())
            }
            TriggerMode::ExternalFsin {
                frames_per_trigger,
                ext_vsync_sync,
            } => {
                if frames_per_trigger == 0 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                self.write_reg_async(reg::PSV_CTRL, 0x01).await?;
                self.write_reg_async(reg::LP_CTRL, LP_CTRL_FSIN_WAKEUP)
                    .await?;
                self.write_reg_async(reg::FRAME_ON_NUM, frames_per_trigger)
                    .await?;
                self.write_reg_async(reg::LP_SLEEP_HI, 0x00).await?;
                self.write_reg_async(reg::LP_SLEEP_LO, 0x7F).await?;
                self.write_reg_async(
                    reg::TIMING_EXT_VSYNC,
                    if ext_vsync_sync {
                        TIMING_EXT_VSYNC_EN
                    } else {
                        0x00
                    },
                )
                .await?;
                let prev = self.trigger;
                self.trigger = mode;
                if let Err(err) = self
                    .write_reg_async(reg::SC_CTRL_06, self.sc_ctrl_06_value())
                    .await
                {
                    self.trigger = prev;
                    return Err(err);
                }
                self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
                self.streaming = false;
                Ok(())
            }
        }
    }

    /// Async twin of [`read_vts`](Self::read_vts).
    pub async fn read_vts_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::TIMING_VTS_HI).await?;
        let lo = self.read_reg_async(reg::TIMING_VTS_HI + 1).await?;
        Ok(u16::from_be_bytes([hi, lo]) & VTS_MAX)
    }

    /// Async twin of [`read_exposure_lines`](Self::read_exposure_lines).
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        let b0 = self.read_reg_async(reg::EXPOSURE_HI).await?;
        let b1 = self.read_reg_async(reg::EXPOSURE_MID).await?;
        let b2 = self.read_reg_async(reg::EXPOSURE_LO).await?;
        Ok(unpack_exposure_lines([b0, b1, b2]))
    }

    /// Async twin of [`read_exposure_us`](Self::read_exposure_us).
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        let lines = self.read_exposure_lines_async().await?;
        Ok(self.mode.lines_to_exposure_us(lines))
    }

    /// Async twin of [`read_gain_code`](Self::read_gain_code).
    pub async fn read_gain_code_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::AGAIN).await
    }

    /// Async twin of [`read_gain_q8`](Self::read_gain_q8).
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        Ok(gain_code_to_q8(self.read_gain_code_async().await?))
    }

    /// Async twin of [`read_flips`](Self::read_flips).
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        let fmt1 = self.read_reg_async(reg::TIMING_FORMAT1).await?;
        let fmt2 = self.read_reg_async(reg::TIMING_FORMAT2).await?;
        Ok(((fmt2 & HFLIP_BIT) != 0, (fmt1 & VFLIP_BIT) != 0))
    }

    /// Async twin of [`read_strobe_frame_span`](Self::read_strobe_frame_span).
    pub async fn read_strobe_frame_span_async(&mut self) -> Result<u32> {
        let b3 = self.read_reg_async(reg::STROBE_FRAME_SPAN_3).await?;
        let b2 = self.read_reg_async(reg::STROBE_FRAME_SPAN_2).await?;
        let b1 = self.read_reg_async(reg::STROBE_FRAME_SPAN_1).await?;
        let b0 = self.read_reg_async(reg::STROBE_FRAME_SPAN_0).await?;
        Ok(u32::from_be_bytes([b3, b2, b1, b0]))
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

    async fn apply_flips_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::TIMING_FORMAT1, self.format1_value())
            .await?;
        self.write_reg_async(reg::TIMING_FORMAT2, self.format2_value())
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov9281<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov9281::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov9281::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9281::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9281::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9281::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9281::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9281::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov9281<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov9281::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov9281::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9281::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov9281<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov9281::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov9281::set_vts_async(self, vts).await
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
        let full = Mode::Full1280x800.info();
        // 160_000_000 / (1456 * 910) = 120.758... -> 1208 (120.8 fps)
        assert_eq!(full.max_fps_x10(), 1_208);
        assert_eq!(full.vts_for_fps_x10(600), Some(1_832)); // ~60.0 fps
        assert_eq!(full.frame_rate_hz_x10(1_832), 600);
        assert_eq!(full.vts_for_fps_x10(0), None);

        let hd = Mode::Hd1280x720.info();
        assert_eq!(hd.max_fps_x10(), 1_324); // 132.4 fps at min VTS 830
        assert_eq!(hd.frame_rate_hz_x10(hd.default_vts), 1_208);

        let binned = Mode::Binned640x400.info();
        // 160_000_000 / (1456 * 504) = 218.03... -> 2180 (218.0 fps)
        assert_eq!(binned.max_fps_x10(), 2_180);

        // Exposure round-trip: 1 line = 1456 / 160 MHz = 9.1 us; 100 lines = 910 us exact!
        assert_eq!(full.lines_to_exposure_us(100), 910);
        assert_eq!(full.exposure_us_to_lines(910), 100);
        assert_eq!(unpack_exposure_lines(pack_exposure_lines(885)), 885);

        // Gain Q8.8 <-> 1/16x code
        assert_eq!(gain_q8_to_code(256), 0x10); // 1.0x
        assert_eq!(gain_q8_to_code(512), 0x20); // 2.0x
        assert_eq!(gain_q8_to_code(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_code(u16::MAX), AGAIN_MAX);
        assert_eq!(gain_code_to_q8(0x20), 512);

        // RAW10 / RAW8 format descriptors
        assert_eq!(RawFormat::default(), RawFormat::Raw10);
        assert_eq!(RawFormat::Raw10.bits_per_pixel(), 10);
        assert_eq!(RawFormat::Raw10.csi2_data_type(), 0x2B);
        assert_eq!(RawFormat::Raw10.regs(), RAW10_FORMAT_REGS);
        assert_eq!(RawFormat::Raw8.bits_per_pixel(), 8);
        assert_eq!(RawFormat::Raw8.csi2_data_type(), 0x2A);
        assert_eq!(RawFormat::Raw8.regs(), RAW8_FORMAT_REGS);

        // Strobe and trigger defaults
        let disabled = StrobeConfig::disabled();
        assert!(!disabled.enabled);
        assert_eq!(disabled.frame_span, DEFAULT_STROBE_FRAME_SPAN);
        assert_eq!(StrobeConfig::default(), disabled);
        assert_eq!(TriggerMode::default(), TriggerMode::FreeRunning);
    }
}
