//! Generic, board-agnostic OmniVision OV2311 2 MP (`1600x1300`) monochrome global-shutter 2-lane
//! MIPI-CSI CMOS image sensor driver over I2C / SCCB (`0x60` / `0x10`, 16-bit big-endian register
//! addresses).
//!
//! Status: `untested on board`.
//!
//! Supports full-resolution `1600x1300 @ 60 FPS` (`RAW8` / `RAW10`) and 2x2-binned `800x650 @ 120
//! FPS` global-shutter modes, plus caller-supplied board-specific initialization tables via
//! [`Ov2311::init_with_table`]. All exposure, `VTS`, frame-rate, and Q8.8 analog-gain conversions
//! use pure 32-bit chunked integer arithmetic with zero floating-point codegen, zero `__udivdi3`,
//! and zero steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, chip ID (`0x300A`/`0x300B` = `0x2311`, revision `0x300C`), 160 MHz pixel
//! rate (`HTS = 2000`, `VTS = 1334` / `666`), 20-bit Q12.4 exposure packing (`0x3500..=0x3502`),
//! `1/16x` linear analog gain (`0x3509`, `0x10..=0xF8`), horizontal/vertical flips
//! (`0x3820`/`0x3821`), group hold (`0x3208`), and test pattern control (`0x5E00`) are transcribed
//! from the OmniVision OV2311 datasheet and open-source Linux V4L2 OV2311 drivers.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C / SCCB address (`SID` low).
pub const DEFAULT_ADDRESS: u8 = 0x60;
/// Alternate 7-bit I2C / SCCB address (`SID` high).
pub const ALT_ADDRESS: u8 = 0x10;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x300A` = `0x23`, `CHIP_ID_LO` `0x300B` = `0x11`).
pub const CHIP_ID: u16 = 0x2311;

/// Full active pixel array width (1600).
pub const ARRAY_WIDTH: u16 = 1_600;
/// Full active pixel array height (1300).
pub const ARRAY_HEIGHT: u16 = 1_300;

/// Nominal 2-lane MIPI pixel clock in Hz (`160 MHz`).
pub const PIXEL_RATE_HZ: u32 = 160_000_000;
/// Standard horizontal total size (`HTS`, `2000` pixel clocks = `12.5 us/line` at 160 MHz).
pub const DEFAULT_HTS: u16 = 2_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x380E`/`0x380F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum whole-line exposure.
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure in whole lines (`12`).
pub const EXPOSURE_MARGIN: u16 = 12;

/// Minimum linear analog gain register code (`0x10` = `1.0x`, step `1/16x`).
pub const AGAIN_MIN: u8 = 0x10;
/// Maximum linear analog gain register code (`0xF8` = `15.5x`).
pub const AGAIN_MAX: u8 = 0xF8;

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

/// OmniVision OV2311 16-bit register map.
pub mod reg {
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Chip ID high byte (`0x23`).
    pub const CHIP_ID_HI: u16 = 0x300A;
    /// Chip ID low byte (`0x11`).
    pub const CHIP_ID_LO: u16 = 0x300B;
    /// Silicon revision register.
    pub const CHIP_REV: u16 = 0x300C;
    /// Group parameter hold (`0x00` start, `0x10` end, `0xA0` quick launch).
    pub const GROUP_HOLD: u16 = 0x3208;
    /// Exposure high byte (bits `[3:0]` = `raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3500;
    /// Exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3501;
    /// Exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3502;
    /// Analog gain high byte (`0x00` for standard `1x..15.5x` range).
    pub const AGAIN_HI: u16 = 0x3508;
    /// Linear analog gain (`0x10` = `1.0x` .. `0xF8` = `15.5x`).
    pub const AGAIN_LO: u16 = 0x3509;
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
    /// MIPI CSI-2 pixel data format (`0x2A` = RAW8, `0x2B` = RAW10).
    pub const MIPI_DATA_TYPE: u16 = 0x4814;
    /// MIPI TX bit-width select (`0x08` = 8-bit, `0x0A` = 10-bit).
    pub const MIPI_BIT_MODE: u16 = 0x3030;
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

/// Output pixel bit depth (`MIPI_DATA_TYPE` & `MIPI_BIT_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelDepth {
    /// 8-bit RAW8 (`CSI-2 DT 0x2A`).
    Raw8,
    /// 10-bit RAW10 (`CSI-2 DT 0x2B`, native ADC depth).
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

    const fn bit_mode(self) -> u8 {
        match self {
            Self::Raw8 => 0x08,
            Self::Raw10 => 0x0A,
        }
    }
}

/// Common 24 MHz XCLK / 2-lane MIPI initialization registers for OV2311.
pub const COMMON_INIT_REGS: &[RegVal] = &[
    RegVal::new(0x0100, 0x00),
    RegVal::new(0x0302, 0x32),
    RegVal::new(0x030E, 0x02),
    RegVal::new(0x3001, 0x00),
    RegVal::new(0x3004, 0x00),
    RegVal::new(0x3005, 0x00),
    RegVal::new(0x3006, 0x04),
    RegVal::new(0x3011, 0x0A),
    RegVal::new(0x3013, 0x18),
    RegVal::new(0x3022, 0x01),
    RegVal::new(0x3503, 0x08),
    RegVal::new(0x3508, 0x00),
    RegVal::new(0x4000, 0x81),
    RegVal::new(0x4001, 0x40),
    RegVal::new(0x4010, 0x40),
    RegVal::new(0x4800, 0x00),
    RegVal::new(0x5000, 0x9F),
    RegVal::new(0x5001, 0x00),
    RegVal::new(0x5E00, 0x00),
];

/// Mode register table for full-resolution `1600x1300` @ 60.0 FPS (`HTS = 2000`, `VTS = 1334`).
pub const MODE_1600X1300_60FPS_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x00),
    RegVal::new(0x3804, 0x06),
    RegVal::new(0x3805, 0x4F),
    RegVal::new(0x3806, 0x05),
    RegVal::new(0x3807, 0x23),
    RegVal::new(0x3808, 0x06),
    RegVal::new(0x3809, 0x40),
    RegVal::new(0x380A, 0x05),
    RegVal::new(0x380B, 0x14),
    RegVal::new(0x380C, 0x07),
    RegVal::new(0x380D, 0xD0),
    RegVal::new(0x380E, 0x05),
    RegVal::new(0x380F, 0x36),
    RegVal::new(0x3810, 0x00),
    RegVal::new(0x3811, 0x08),
    RegVal::new(0x3812, 0x00),
    RegVal::new(0x3813, 0x08),
    RegVal::new(0x3814, 0x11),
    RegVal::new(0x3815, 0x11),
    RegVal::new(0x3820, 0x40),
    RegVal::new(0x3821, 0x00),
];

/// Mode register table for 2x2-binned `800x650` @ 120.1 FPS (`HTS = 2000`, `VTS = 666`).
pub const MODE_800X650_120FPS_REGS: &[RegVal] = &[
    RegVal::new(0x3800, 0x00),
    RegVal::new(0x3801, 0x00),
    RegVal::new(0x3802, 0x00),
    RegVal::new(0x3803, 0x00),
    RegVal::new(0x3804, 0x06),
    RegVal::new(0x3805, 0x4F),
    RegVal::new(0x3806, 0x05),
    RegVal::new(0x3807, 0x23),
    RegVal::new(0x3808, 0x03),
    RegVal::new(0x3809, 0x20),
    RegVal::new(0x380A, 0x02),
    RegVal::new(0x380B, 0x8A),
    RegVal::new(0x380C, 0x07),
    RegVal::new(0x380D, 0xD0),
    RegVal::new(0x380E, 0x02),
    RegVal::new(0x380F, 0x9A),
    RegVal::new(0x3810, 0x00),
    RegVal::new(0x3811, 0x04),
    RegVal::new(0x3812, 0x00),
    RegVal::new(0x3813, 0x04),
    RegVal::new(0x3814, 0x31),
    RegVal::new(0x3815, 0x31),
    RegVal::new(0x3820, 0x41),
    RegVal::new(0x3821, 0x01),
];

/// Built-in OmniVision OV2311 global-shutter operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1600 x 1300` @ 60.0 FPS (`HTS = 2000`, `VTS = 1334`).
    #[default]
    Full1600x1300Fps60,
    /// 2x2-binned `800 x 650` @ 120.1 FPS (`HTS = 2000`, `VTS = 666`).
    Binned800x650Fps120,
}

impl Mode {
    /// Returns the mode's resolution and pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1600x1300Fps60 => ModeInfo {
                width: 1_600,
                height: 1_300,
                hts: DEFAULT_HTS,
                default_vts: 1_334,
                min_vts: 1_334,
                pixel_rate_hz: PIXEL_RATE_HZ,
                base_fmt1: 0x40,
                base_fmt2: 0x00,
            },
            Self::Binned800x650Fps120 => ModeInfo {
                width: 800,
                height: 650,
                hts: DEFAULT_HTS,
                default_vts: 666,
                min_vts: 666,
                pixel_rate_hz: PIXEL_RATE_HZ,
                base_fmt1: 0x41,
                base_fmt2: 0x01,
            },
        }
    }

    /// Returns the mode-specific register table.
    pub const fn regs(self) -> &'static [RegVal] {
        match self {
            Self::Full1600x1300Fps60 => MODE_1600X1300_60FPS_REGS,
            Self::Binned800x650Fps120 => MODE_800X650_120FPS_REGS,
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
    /// Base `TIMING_FORMAT1` (`0x3820`) value before `VFLIP_BIT`.
    pub base_fmt1: u8,
    /// Base `TIMING_FORMAT2` (`0x3821`) value before `HFLIP_BIT`.
    pub base_fmt2: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VTS_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            let num = (exposure_us as u64) * 160u64;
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
            div_u64_by_u16(num.saturating_add(80), 160)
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

/// Built-in pattern generator modes (`reg::TEST_PATTERN` `0x5E00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout (`0x00`).
    #[default]
    Disabled,
    /// Gray / color bars (`0x80`).
    Bars,
    /// Pseudo-random data (`0x81`).
    RandomData,
    /// Alternating squares (`0x82`).
    Squares,
    /// Solid black image (`0x83`).
    BlackImage,
}

impl TestPattern {
    const fn reg_value(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::Bars => 0x80,
            Self::RandomData => 0x81,
            Self::Squares => 0x82,
            Self::BlackImage => 0x83,
        }
    }
}

/// Static sensor configuration for [`Ov2311::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (`0x60` default, `0x10` alternate).
    pub address: u8,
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
            depth: PixelDepth::Raw10,
            hflip: false,
            vflip: false,
        }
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

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an OV2311
/// `1/16x` analog gain code (`0x10..=0xF8`, `1.0x..=15.5x`).
pub const fn gain_q8_to_reg(gain_q8: u16) -> u8 {
    let raw = ((gain_q8 as u32) + 8) >> 4;
    if raw < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if raw > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        raw as u8
    }
}

/// Converts an OV2311 `1/16x` analog gain register code (`0x10..=0xF8`) back into Q8.8 (`256` = `1.0x`).
pub const fn reg_to_gain_q8(code: u8) -> u16 {
    let clamped = if code < AGAIN_MIN {
        AGAIN_MIN
    } else if code > AGAIN_MAX {
        AGAIN_MAX
    } else {
        code
    };
    (clamped as u16) << 4
}

/// Packs whole exposure `lines` into the 3-byte Q12.4 (`0x3500..=0x3502`) register payload.
pub const fn pack_exposure_lines(lines: u16) -> [u8; 3] {
    let raw = (lines as u32) << 4;
    [
        ((raw >> 16) & 0x0F) as u8,
        ((raw >> 8) & 0xFF) as u8,
        (raw & 0xFF) as u8,
    ]
}

/// Generic OmniVision OV2311 2 MP monochrome global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Ov2311<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    again: u8,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov2311<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1600x1300Fps60.info();
        Ok(Self {
            bus,
            config,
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

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x60`) with RAW10 defaults.
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1600x1300Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                depth: PixelDepth::Raw10,
                hflip: false,
                vflip: false,
            },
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

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `1/16x` analog gain register code (`0x10..=0xF8`).
    pub const fn gain_reg(&self) -> u8 {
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

    const fn fmt1_byte(&self) -> u8 {
        if self.vflip {
            self.mode.base_fmt1 | VFLIP_BIT
        } else {
            self.mode.base_fmt1 & !VFLIP_BIT
        }
    }

    const fn fmt2_byte(&self) -> u8 {
        if self.hflip {
            self.mode.base_fmt2 | HFLIP_BIT
        } else {
            self.mode.base_fmt2 & !HFLIP_BIT
        }
    }
}

impl<I: I2c> Ov2311<I> {
    /// Reads the 16-bit product ID (`0x300A`/`0x300B`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the 8-bit silicon revision register (`0x300C`).
    pub fn read_chip_rev(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_REV)
    }

    /// Probes `0x300A`/`0x300B`, returning `Status::NO_DEVICE` if the ID is not [`CHIP_ID`] (`0x2311`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x0103 = 0x01`) and waits 5 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, loads `COMMON_INIT_REGS` + `mode.regs()`, applies `PixelDepth`, flips,
    /// default exposure, and 1.0x gain while remaining in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_table(COMMON_INIT_REGS)?;
        self.write_table(mode.regs())?;
        self.write_reg(reg::MIPI_DATA_TYPE, self.config.depth.csi_dt())?;
        self.write_reg(reg::MIPI_BIT_MODE, self.config.depth.bit_mode())?;
        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.write_reg(reg::TIMING_FORMAT1, self.fmt1_byte())?;
        self.write_reg(reg::TIMING_FORMAT2, self.fmt2_byte())?;
        self.write_exposure_raw(self.exposure_lines)?;
        self.write_reg(reg::AGAIN_HI, 0x00)?;
        self.write_reg(reg::AGAIN_LO, self.again)?;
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
        self.again = AGAIN_MIN;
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
        self.write_u16_be(reg::TIMING_VTS_HI, clamped)?;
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

    /// Sets exposure in microseconds, returning whole lines applied.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets `1/16x` analog gain register code (`0x10..=0xF8`, clamped).
    pub fn set_gain_reg(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::AGAIN_LO, clamped)?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 (`256` = `1.0x`), returning the `1/16x` register code applied.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u8> {
        self.set_gain_reg(gain_q8_to_reg(gain_q8))
    }

    /// Atomically updates exposure and gain on the next frame boundary via `GROUP_HOLD` (`0x3208`).
    pub fn set_exposure_and_gain_grouped(&mut self, lines: u16, gain_reg: u8) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_reg.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)?;
        self.write_exposure_raw(exp)?;
        self.write_reg(reg::AGAIN_LO, gain)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_END)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)?;
        self.exposure_lines = exp;
        self.again = gain;
        Ok((exp, gain))
    }

    /// Enables or disables horizontal mirror (`TIMING_FORMAT2` `0x3821` bit 2) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg(reg::TIMING_FORMAT2, self.fmt2_byte()) {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables vertical flip (`TIMING_FORMAT1` `0x3820` bit 2) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg(reg::TIMING_FORMAT1, self.fmt1_byte()) {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables the built-in test pattern generator (`0x5E00`).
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
}

impl<I: I2c> CameraControl for Ov2311<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov2311::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov2311::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2311::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2311::set_gain_q8(self, gain_q8).map(u16::from)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2311::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov2311::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov2311::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov2311<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`read_chip_rev`](Self::read_chip_rev).
    pub async fn read_chip_rev_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::CHIP_REV).await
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
        self.write_table_async(COMMON_INIT_REGS).await?;
        self.write_table_async(mode.regs()).await?;
        self.write_reg_async(reg::MIPI_DATA_TYPE, self.config.depth.csi_dt())
            .await?;
        self.write_reg_async(reg::MIPI_BIT_MODE, self.config.depth.bit_mode())
            .await?;
        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.write_reg_async(reg::TIMING_FORMAT1, self.fmt1_byte())
            .await?;
        self.write_reg_async(reg::TIMING_FORMAT2, self.fmt2_byte())
            .await?;
        self.write_exposure_raw_async(self.exposure_lines).await?;
        self.write_reg_async(reg::AGAIN_HI, 0x00).await?;
        self.write_reg_async(reg::AGAIN_LO, self.again).await?;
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
        self.again = AGAIN_MIN;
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
        self.write_u16_be_async(reg::TIMING_VTS_HI, clamped).await?;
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

    /// Async twin of [`set_gain_reg`](Self::set_gain_reg).
    pub async fn set_gain_reg_async(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg_async(reg::AGAIN_LO, clamped).await?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u8> {
        self.set_gain_reg_async(gain_q8_to_reg(gain_q8)).await
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_reg: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_reg.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
            .await?;
        self.write_exposure_raw_async(exp).await?;
        self.write_reg_async(reg::AGAIN_LO, gain).await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_END)
            .await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
            .await?;
        self.exposure_lines = exp;
        self.again = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self
            .write_reg_async(reg::TIMING_FORMAT2, self.fmt2_byte())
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
            .write_reg_async(reg::TIMING_FORMAT1, self.fmt1_byte())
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
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov2311<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov2311::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov2311::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2311::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2311::set_gain_q8_async(self, gain_q8)
            .await
            .map(u16::from)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2311::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2311::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2311::set_vflip_async(self, flip).await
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
    fn mode_fps_exposure_and_gain_math_are_exact_integer() {
        let full = Mode::Full1600x1300Fps60.info();
        assert_eq!(full.max_fps_x10(), 600); // 160e6 / (2000 * 1334) = 59.97 -> 600
        assert_eq!(full.vts_for_fps_x10(300), Some(2_667));
        assert_eq!(full.frame_rate_hz_x10(2_667), 300);
        assert_eq!(full.vts_for_fps_x10(0), None);
        // 1 line = 2000 / 160 MHz = 12.5 us -> 320 lines = 4000 us EXACT.
        assert_eq!(full.lines_to_exposure_us(320), 4_000);
        assert_eq!(full.exposure_us_to_lines(4_000), 320);

        let bin = Mode::Binned800x650Fps120.info();
        assert_eq!(bin.max_fps_x10(), 1_201); // 160e6 / (2000 * 666) = 120.12 fps

        // Gain Q8.8 <-> 1/16x code.
        assert_eq!(gain_q8_to_reg(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_reg(256), 0x10);
        assert_eq!(gain_q8_to_reg(512), 0x20);
        assert_eq!(gain_q8_to_reg(u16::MAX), AGAIN_MAX);
        assert_eq!(reg_to_gain_q8(0x10), 256);
        assert_eq!(reg_to_gain_q8(0x20), 512);

        // 20-bit Q12.4 exposure packing.
        assert_eq!(pack_exposure_lines(0x0320), [0x00, 0x32, 0x00]);
    }
}
