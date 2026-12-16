//! Generic, board-agnostic OmniVision OV13850 13 MP (`4224x3136`) 2-lane / 4-lane MIPI-CSI RAW10
//! CMOS image sensor driver over I2C / SCCB (`0x10` / `0x36`, 16-bit big-endian register
//! addresses).
//!
//! Status: `untested on board`.
//!
//! Supports full-resolution 13 MP `4224x3136 @ 15 FPS` (`Full4224x3136Fps15`), 4K UHD
//! `3840x2160 @ 30 FPS` (`Uhd3840x2160Fps30`), 2x2-binned `1920x1080 @ 60 FPS`
//! (`Hd1920x1080Fps60`), and 2x2-binned cropped `1280x720 @ 120 FPS` (`Hd1280x720Fps120`) modes
//! on 4-lane MIPI-CSI (and half-rate 7.5/15/30/60 FPS on 2-lane MIPI-CSI), plus caller-supplied
//! board-specific initialization tables via [`Ov13850::init_with_table`]. All exposure, `VTS`,
//! frame-rate, and `1/16x` analog + `1/1024x` digital gain math uses pure 32-bit chunked integer
//! arithmetic with zero floating-point codegen, zero `__udivdi3`, and zero steady-state heap
//! allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, chip ID (`0x300A`/`0x300B` = `0xD850`, revision `0x302A`), MIPI PHY lane
//! select (`0x3018`: `0x32` = 2-lane, `0x72` = 4-lane), 240 MHz 4-lane / 120 MHz 2-lane SCLK,
//! 20-bit Q12.4 exposure packing (`0x3500..=0x3502`), `1/16x` linear analog gain (`0x350A`/`0x350B`,
//! `0x0010..=0x00F8`), digital MWB gain (`0x5056..=0x505B`), ISP + sensor flips (`0x3820`/`0x3821`
//! `0x06`), group hold (`0x3208`), and test pattern control (`0x4503`) are transcribed from Linux
//! mainline `drivers/media/i2c/ov13850.c` and the OmniVision OV13850 datasheet.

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

/// Default 7-bit I2C / SCCB address (`0x10`, `SID = 0`).
pub const DEFAULT_ADDRESS: u8 = 0x10;
/// Alternate 7-bit I2C / SCCB address (`0x36`, `SID = 1`).
pub const ALT_ADDRESS: u8 = 0x36;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x300A` = `0xD8`, `CHIP_ID_LO` `0x300B` = `0x50`).
pub const CHIP_ID: u16 = 0xD850;

/// Full active pixel array width (4224).
pub const ARRAY_WIDTH: u16 = 4_224;
/// Full active pixel array height (3136).
pub const ARRAY_HEIGHT: u16 = 3_136;

/// Nominal 4-lane MIPI RAW10 SCLK in Hz (`240 MHz`).
pub const SCLK_4LANE_HZ: u32 = 240_000_000;
/// Nominal 2-lane MIPI RAW10 SCLK in Hz (`120 MHz`, half of 4-lane).
pub const SCLK_2LANE_HZ: u32 = 120_000_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x380E`/`0x380F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum whole-line exposure.
pub const EXPOSURE_MIN: u16 = 4;
/// Required margin between `VTS` and maximum exposure in whole lines (`8`).
pub const EXPOSURE_MARGIN: u16 = 8;

/// Minimum `1/16x` linear analog gain register code (`0x0010` = `16` = `1.0x`).
pub const AGAIN_MIN: u16 = 0x0010;
/// Maximum `1/16x` linear analog gain register code (`0x00F8` = `248` = `15.5x`, OV13850 DS).
pub const AGAIN_MAX: u16 = 0x00F8;

/// Minimum `1/1024x` manual white-balance / digital gain register code (`0x0400` = `1.0x`).
pub const DGAIN_MIN: u16 = 0x0400;
/// Maximum `1/1024x` manual white-balance / digital gain register code (`0x0FFF` = `3.999x`).
pub const DGAIN_MAX: u16 = 0x0FFF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 5;

/// `FORMAT1` (`0x3820`) vertical flip bits (ISP bit 2 + sensor bit 1).
const VFLIP_BITS: u8 = 0x06;
/// `FORMAT2` (`0x3821`) horizontal mirror bits (ISP bit 2 + sensor bit 1).
const HFLIP_BITS: u8 = 0x06;

/// `GROUP_ACCESS` (`0x3208`) opcodes.
const GROUP_HOLD_START: u8 = 0x00;
const GROUP_HOLD_END: u8 = 0x10;
const GROUP_HOLD_LAUNCH: u8 = 0xA0;

/// OmniVision OV13850 16-bit register map (Linux mainline `drivers/media/i2c/ov13850.c`).
pub mod reg {
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Chip ID high byte (`0xD8`).
    pub const CHIP_ID_HI: u16 = 0x300A;
    /// Chip ID low byte (`0x50`).
    pub const CHIP_ID_LO: u16 = 0x300B;
    /// MIPI PHY lane configuration (`0x32` = 2-lane, `0x72` = 4-lane).
    pub const MIPI_PHY_CTRL: u16 = 0x3018;
    /// Silicon revision register (`0xB1` R1A, `0xB2` R2A).
    pub const CHIP_REV: u16 = 0x302A;
    /// Group parameter access (`0x00` start, `0x10` end, `0xA0` quick launch).
    pub const GROUP_ACCESS: u16 = 0x3208;
    /// Exposure high byte (bits `[3:0]` = `raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3500;
    /// Exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3501;
    /// Exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3502;
    /// Analog gain high byte (`gain[10:8]`).
    pub const GAIN_HI: u16 = 0x350A;
    /// Analog gain low byte (`gain[7:0]`, `16` = `1.0x`, `248` = `15.5x`).
    pub const GAIN_LO: u16 = 0x350B;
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
    /// Horizontal subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_X_INC: u16 = 0x3814;
    /// Vertical subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_Y_INC: u16 = 0x3815;
    /// Format 1: vertical flip (`0x06`) and vertical binning (`bit 0`).
    pub const FORMAT1: u16 = 0x3820;
    /// Format 2: horizontal mirror (`0x06`) and horizontal binning (`bit 0`).
    pub const FORMAT2: u16 = 0x3821;
    /// Built-in test pattern control (`0x00` off, `0x80` bars, `0x81` random, `0x82` squares).
    pub const TEST_PATTERN: u16 = 0x4503;
    /// Manual white-balance / digital gain red high byte (`0x0400` = `1.0x`).
    pub const MWB_RED_GAIN_HI: u16 = 0x5056;
    /// Manual white-balance / digital gain green high byte (`0x0400` = `1.0x`).
    pub const MWB_GREEN_GAIN_HI: u16 = 0x5058;
    /// Manual white-balance / digital gain blue high byte (`0x0400` = `1.0x`).
    pub const MWB_BLUE_GAIN_HI: u16 = 0x505A;
}

/// MIPI CSI-2 data-lane configuration supported by the OV13850.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MipiLanes {
    /// 2-lane MIPI CSI-2 (`MIPI_PHY_CTRL = 0x32`, `120 MHz` SCLK).
    Two,
    /// 4-lane MIPI CSI-2 (`MIPI_PHY_CTRL = 0x72`, `240 MHz` SCLK).
    #[default]
    Four,
}

impl MipiLanes {
    /// Active data-lane count (`2` or `4`).
    pub const fn count(self) -> u8 {
        match self {
            Self::Two => 2,
            Self::Four => 4,
        }
    }

    /// Nominal SCLK rate in Hz for this lane profile.
    pub const fn sclk_hz(self) -> u32 {
        match self {
            Self::Two => SCLK_2LANE_HZ,
            Self::Four => SCLK_4LANE_HZ,
        }
    }

    const fn mipi_phy_ctrl(self) -> u8 {
        match self {
            Self::Two => 0x32,
            Self::Four => 0x72,
        }
    }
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

/// Built-in OmniVision OV13850 MIPI-CSI RAW10 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 13 MP `4224 x 3136` @ 15.0 FPS on 4-lane (7.5 FPS on 2-lane; `HTS = 4800`, `VTS = 3333`).
    #[default]
    Full4224x3136Fps15,
    /// 4K UHD `3840 x 2160` @ 30.0 FPS on 4-lane (15.0 FPS on 2-lane; `HTS = 3600`, `VTS = 2222`).
    Uhd3840x2160Fps30,
    /// 2x2-binned Full HD `1920 x 1080` @ 60.0 FPS on 4-lane (30.0 FPS on 2-lane; `HTS = 3600`, `VTS = 1111`).
    Hd1920x1080Fps60,
    /// 2x2-binned cropped HD `1280 x 720` @ 120.0 FPS on 4-lane (60.0 FPS on 2-lane; `HTS = 2500`, `VTS = 800`).
    Hd1280x720Fps120,
}

impl Mode {
    /// Returns the mode's 4-lane readout window, binning, and timing metadata.
    pub const fn info(self) -> ModeInfo {
        self.info_for_lanes(MipiLanes::Four)
    }

    /// Returns the mode's readout window, binning, and timing metadata for `lanes`.
    pub const fn info_for_lanes(self, lanes: MipiLanes) -> ModeInfo {
        let sclk = lanes.sclk_hz();
        match self {
            Self::Full4224x3136Fps15 => ModeInfo {
                width: 4_224,
                height: 3_136,
                x_start: 16,
                y_start: 8,
                x_end: 4_239,
                y_end: 3_143,
                hts: 4_800,
                default_vts: 3_333,
                min_vts: 3_333,
                pixel_rate_hz: sclk,
                xy_inc: 0x11,
                base_fmt1: 0x00,
                base_fmt2: 0x00,
            },
            Self::Uhd3840x2160Fps30 => ModeInfo {
                width: 3_840,
                height: 2_160,
                x_start: 208,
                y_start: 496,
                x_end: 4_047,
                y_end: 2_655,
                hts: 3_600,
                default_vts: 2_222,
                min_vts: 2_222,
                pixel_rate_hz: sclk,
                xy_inc: 0x11,
                base_fmt1: 0x00,
                base_fmt2: 0x00,
            },
            Self::Hd1920x1080Fps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                x_start: 208,
                y_start: 496,
                x_end: 4_047,
                y_end: 2_655,
                hts: 3_600,
                default_vts: 1_111,
                min_vts: 1_111,
                pixel_rate_hz: sclk,
                xy_inc: 0x31,
                base_fmt1: 0x01,
                base_fmt2: 0x01,
            },
            Self::Hd1280x720Fps120 => ModeInfo {
                width: 1_280,
                height: 720,
                x_start: 848,
                y_start: 856,
                x_end: 3_407,
                y_end: 2_295,
                hts: 2_500,
                default_vts: 800,
                min_vts: 800,
                pixel_rate_hz: sclk,
                xy_inc: 0x31,
                base_fmt1: 0x01,
                base_fmt2: 0x01,
            },
        }
    }
}

/// Active mode geometry and SCLK timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Array X start coordinate.
    pub x_start: u16,
    /// Array Y start coordinate.
    pub y_start: u16,
    /// Array X end coordinate.
    pub x_end: u16,
    /// Array Y end coordinate.
    pub y_end: u16,
    /// Horizontal total size (`HTS`) in SCLK periods.
    pub hts: u16,
    /// Default vertical total size (`VTS`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// SCLK rate in Hz (`240 MHz` 4-lane, `120 MHz` 2-lane).
    pub pixel_rate_hz: u32,
    /// Subsampling increment written to `TIMING_X_INC` / `TIMING_Y_INC`.
    pub xy_inc: u8,
    /// Base `FORMAT1` (`0x3820`) value before `VFLIP_BITS`.
    pub base_fmt1: u8,
    /// Base `FORMAT2` (`0x3821`) value before `HFLIP_BITS`.
    pub base_fmt2: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VTS_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == SCLK_4LANE_HZ {
            let num = (exposure_us as u64) * 240u64;
            div_u64_by_u16(num.saturating_add((self.hts as u64) / 2), self.hts)
        } else if self.pixel_rate_hz == SCLK_2LANE_HZ {
            let num = (exposure_us as u64) * 120u64;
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
        let us = if self.pixel_rate_hz == SCLK_4LANE_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(120), 240)
        } else if self.pixel_rate_hz == SCLK_2LANE_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(60), 120)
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

    /// Nominal frame rate in tenths of a hertz at [`default_vts`](Self::default_vts).
    pub const fn default_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.default_vts)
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

/// Built-in pattern generator modes (`reg::TEST_PATTERN` `0x4503`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout (`0x00`).
    #[default]
    Disabled,
    /// Color bars (`0x80`).
    ColorBars,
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
            Self::ColorBars => 0x80,
            Self::RandomData => 0x81,
            Self::Squares => 0x82,
            Self::BlackImage => 0x83,
        }
    }
}

/// Static sensor configuration for [`Ov13850::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (`0x10` default, `0x36` alternate).
    pub address: u8,
    /// MIPI CSI-2 data-lane profile (`MipiLanes::Four` default, or `MipiLanes::Two`).
    pub lanes: MipiLanes,
    /// Initial horizontal mirror state.
    pub hflip: bool,
    /// Initial vertical flip state.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            lanes: MipiLanes::Four,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and 4-lane MIPI default.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: MipiLanes::Four,
            hflip: false,
            vflip: false,
        }
    }

    /// Selects 2-lane or 4-lane MIPI CSI-2 configuration.
    pub const fn with_lanes(mut self, lanes: MipiLanes) -> Self {
        self.lanes = lanes;
        self
    }

    /// Sets initial horizontal mirror and vertical flip state.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an OV13850
/// `1/16x` analog gain code (`0x0010..=0x00F8`, `1.0x..=15.5x`).
pub const fn gain_q8_to_analog_reg(gain_q8: u16) -> u16 {
    let raw = ((gain_q8 as u32) + 8) >> 4;
    if raw < AGAIN_MIN as u32 {
        AGAIN_MIN
    } else if raw > AGAIN_MAX as u32 {
        AGAIN_MAX
    } else {
        raw as u16
    }
}

/// Converts an OV13850 `1/16x` analog gain code back into Q8.8 linear gain (`256` = `1.0x`).
pub const fn analog_reg_to_gain_q8(code: u16) -> u16 {
    let clamped = if code < AGAIN_MIN {
        AGAIN_MIN
    } else if code > AGAIN_MAX {
        AGAIN_MAX
    } else {
        code
    };
    clamped << 4
}

/// Converts a Q8.8 digital gain multiplier (`256` = `1.0x`) into `1/1024x` MWB digital gain
/// (`0x0400..=0x0FFF`).
pub const fn gain_q8_to_digital_reg(gain_q8: u16) -> u16 {
    let raw = (gain_q8 as u32) << 2;
    if raw < DGAIN_MIN as u32 {
        DGAIN_MIN
    } else if raw > DGAIN_MAX as u32 {
        DGAIN_MAX
    } else {
        raw as u16
    }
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

/// Generic OmniVision OV13850 13 MP 2-lane / 4-lane MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Ov13850<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    again: u16,
    dgain: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov13850<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full4224x3136Fps15.info_for_lanes(config.lanes);
        Ok(Self {
            bus,
            config,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            again: AGAIN_MIN,
            dgain: DGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a 4-lane driver at [`DEFAULT_ADDRESS`] (`0x10`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full4224x3136Fps15.info_for_lanes(MipiLanes::Four);
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                lanes: MipiLanes::Four,
                hflip: false,
                vflip: false,
            },
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            again: AGAIN_MIN,
            dgain: DGAIN_MIN,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Active 7-bit I2C / SCCB address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Configured MIPI CSI-2 lane count (`Two` or `Four`).
    pub const fn lanes(&self) -> MipiLanes {
        self.config.lanes
    }

    /// Active mode geometry and timing metadata.
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Active vertical total size (`VTS`) in lines.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Active whole-line exposure.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Active `1/16x` analog gain register code (`16..=248`).
    pub const fn analog_gain_reg(&self) -> u16 {
        self.again
    }

    /// Active `1/1024x` MWB digital gain register code (`0x0400..=0x0FFF`).
    pub const fn digital_gain_reg(&self) -> u16 {
        self.dgain
    }

    /// Active horizontal mirror flag.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Active vertical flip flag.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns `true` when streaming is enabled.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Active built-in test pattern mode.
    pub const fn test_pattern(&self) -> TestPattern {
        self.test_pattern
    }

    /// Borrows the underlying I2C bus.
    pub const fn bus(&self) -> &I {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn into_inner(self) -> I {
        self.bus
    }

    const fn max_exposure_lines(&self) -> u16 {
        let lim = self.vts.saturating_sub(EXPOSURE_MARGIN);
        if lim < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            lim
        }
    }

    const fn clamped_exposure(&self, lines: u16) -> u16 {
        let max = self.max_exposure_lines();
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else if lines > max {
            max
        } else {
            lines
        }
    }

    const fn fmt1_byte(&self) -> u8 {
        if self.vflip {
            self.mode.base_fmt1 | VFLIP_BITS
        } else {
            self.mode.base_fmt1 & !VFLIP_BITS
        }
    }

    const fn fmt2_byte(&self) -> u8 {
        if self.hflip {
            self.mode.base_fmt2 | HFLIP_BITS
        } else {
            self.mode.base_fmt2 & !HFLIP_BITS
        }
    }
}

impl<I: I2c> Ov13850<I> {
    /// Reads the 16-bit chip ID (`0x300A`/`0x300B`; expected [`CHIP_ID`] `0xD850`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the silicon revision byte (`0x302A`).
    pub fn read_chip_rev(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_REV)
    }

    /// Verifies that an OV13850 (`CHIP_ID == 0xD850`) responds on the bus.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x0103 = 0x01`) and waits 5 ms for the sensor to settle.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.streaming = false;
        Ok(())
    }

    /// Probes, resets, configures MIPI lane control and a built-in readout `mode`, and leaves
    /// the sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_for_lanes(self.config.lanes);
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.write_reg(reg::MIPI_PHY_CTRL, self.config.lanes.mipi_phy_ctrl())?;
        self.write_u16_be(reg::TIMING_X_START_HI, info.x_start)?;
        self.write_u16_be(reg::TIMING_Y_START_HI, info.y_start)?;
        self.write_u16_be(reg::TIMING_X_END_HI, info.x_end)?;
        self.write_u16_be(reg::TIMING_Y_END_HI, info.y_end)?;
        self.write_u16_be(reg::TIMING_X_OUTPUT_SIZE_HI, info.width)?;
        self.write_u16_be(reg::TIMING_Y_OUTPUT_SIZE_HI, info.height)?;
        self.write_u16_be(reg::TIMING_HTS_HI, info.hts)?;
        self.write_u16_be(reg::TIMING_VTS_HI, info.default_vts)?;
        self.write_reg(reg::TIMING_X_INC, info.xy_inc)?;
        self.write_reg(reg::TIMING_Y_INC, info.xy_inc)?;

        let prev_mode = self.mode;
        self.mode = info;
        if let Err(e) = self.write_reg(reg::FORMAT1, self.fmt1_byte()) {
            self.mode = prev_mode;
            return Err(e);
        }
        if let Err(e) = self.write_reg(reg::FORMAT2, self.fmt2_byte()) {
            self.mode = prev_mode;
            return Err(e);
        }

        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_exposure_raw(self.exposure_lines)?;
        self.write_u16_be(reg::GAIN_HI, self.again)?;
        self.write_dgain_raw(self.dgain)?;
        self.write_reg(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())?;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
        Ok(())
    }

    /// Probes, resets, and replays a board-specific register table with matching `mode` metadata.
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
        self.dgain = DGAIN_MIN;
        self.streaming = false;
        Ok(())
    }

    /// Enters active MIPI streaming (`MODE_SELECT = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Enters software standby (`MODE_SELECT = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size `VTS` clamped to `[mode.min_vts, VTS_MAX]`.
    ///
    /// If current exposure exceeds `new_vts - EXPOSURE_MARGIN`, exposure is clamped down
    /// atomically inside a group-hold transaction.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        let max_exp = clamped.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        let new_exp = self.exposure_lines.min(max_exp);
        if new_exp != self.exposure_lines {
            self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_START)?;
            self.write_u16_be(reg::TIMING_VTS_HI, clamped)?;
            self.write_exposure_raw(new_exp)?;
            self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_END)?;
            self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_LAUNCH)?;
            self.vts = clamped;
            self.exposure_lines = new_exp;
        } else {
            self.write_u16_be(reg::TIMING_VTS_HI, clamped)?;
            self.vts = clamped;
        }
        Ok(clamped)
    }

    /// Programs `VTS` for target `fps_x10` (`Hz * 10`) and returns the achieved rate.
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets whole-line exposure clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_exposure_raw(clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds and returns the applied whole-line count.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets `1/16x` linear analog gain register code clamped to `[AGAIN_MIN, AGAIN_MAX]`.
    pub fn set_analog_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16_be(reg::GAIN_HI, clamped)?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Sets uniform R/G/B `1/1024x` MWB digital gain clamped to `[DGAIN_MIN, DGAIN_MAX]`.
    pub fn set_digital_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_dgain_raw(clamped)?;
        self.dgain = clamped;
        Ok(clamped)
    }

    /// Sets Q8.8 linear analog gain (`256` = `1.0x`) and returns the applied `1/16x` code.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analog_gain_reg(gain_q8_to_analog_reg(gain_q8))
    }

    /// Atomically updates exposure, analog gain, and digital MWB gain using `GROUP_ACCESS`
    /// (`0x3208`).
    pub fn set_exposure_and_gains_grouped(
        &mut self,
        lines: u16,
        again: u16,
        dgain: u16,
    ) -> Result<(u16, u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let ag = again.clamp(AGAIN_MIN, AGAIN_MAX);
        let dg = dgain.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_START)?;
        self.write_exposure_raw(exp)?;
        self.write_u16_be(reg::GAIN_HI, ag)?;
        self.write_dgain_raw(dg)?;
        self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_END)?;
        self.write_reg(reg::GROUP_ACCESS, GROUP_HOLD_LAUNCH)?;
        self.exposure_lines = exp;
        self.again = ag;
        self.dgain = dg;
        Ok((exp, ag, dg))
    }

    /// Updates horizontal mirror (`FORMAT2` `0x3821`) with shadow rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg(reg::FORMAT2, self.fmt2_byte()) {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Updates vertical flip (`FORMAT1` `0x3820`) with shadow rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg(reg::FORMAT1, self.fmt1_byte()) {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Updates both horizontal mirror and vertical flip, rolling back `FORMAT1` and cached state
    /// if the second write fails.
    pub fn set_flips(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let prev_h = self.hflip;
        let prev_v = self.vflip;
        let prev_fmt1 = self.fmt1_byte();
        self.hflip = hflip;
        self.vflip = vflip;
        if let Err(e) = self.write_reg(reg::FORMAT1, self.fmt1_byte()) {
            self.hflip = prev_h;
            self.vflip = prev_v;
            return Err(e);
        }
        if let Err(e) = self.write_reg(reg::FORMAT2, self.fmt2_byte()) {
            let _ = self.write_reg(reg::FORMAT1, prev_fmt1);
            self.hflip = prev_h;
            self.vflip = prev_v;
            return Err(e);
        }
        Ok(())
    }

    /// Configures the built-in test pattern generator (`0x4503`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN, pattern.reg_value())?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register at 16-bit big-endian address `register`.
    pub fn read_reg(&mut self, register: u16) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to 16-bit big-endian address `register`.
    pub fn write_reg(&mut self, register: u16, value: u8) -> Result<()> {
        let [hi, lo] = register.to_be_bytes();
        self.bus
            .write(self.config.address, &[hi, lo, value])
            .map_err(i2c_status)
    }

    /// Replays a sequence of `(register, value)` writes in order.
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

    fn write_dgain_raw(&mut self, code: u16) -> Result<()> {
        let masked = code & 0x0FFF;
        self.write_u16_be(reg::MWB_RED_GAIN_HI, masked)?;
        self.write_u16_be(reg::MWB_GREEN_GAIN_HI, masked)?;
        self.write_u16_be(reg::MWB_BLUE_GAIN_HI, masked)
    }
}

impl<I: I2c> CameraControl for Ov13850<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov13850::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov13850::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov13850::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov13850::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov13850::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov13850::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov13850::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov13850<I> {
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
        let info = mode.info_for_lanes(self.config.lanes);
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.write_reg_async(reg::MIPI_PHY_CTRL, self.config.lanes.mipi_phy_ctrl())
            .await?;
        self.write_u16_be_async(reg::TIMING_X_START_HI, info.x_start)
            .await?;
        self.write_u16_be_async(reg::TIMING_Y_START_HI, info.y_start)
            .await?;
        self.write_u16_be_async(reg::TIMING_X_END_HI, info.x_end)
            .await?;
        self.write_u16_be_async(reg::TIMING_Y_END_HI, info.y_end)
            .await?;
        self.write_u16_be_async(reg::TIMING_X_OUTPUT_SIZE_HI, info.width)
            .await?;
        self.write_u16_be_async(reg::TIMING_Y_OUTPUT_SIZE_HI, info.height)
            .await?;
        self.write_u16_be_async(reg::TIMING_HTS_HI, info.hts)
            .await?;
        self.write_u16_be_async(reg::TIMING_VTS_HI, info.default_vts)
            .await?;
        self.write_reg_async(reg::TIMING_X_INC, info.xy_inc).await?;
        self.write_reg_async(reg::TIMING_Y_INC, info.xy_inc).await?;

        let prev_mode = self.mode;
        self.mode = info;
        if let Err(e) = self.write_reg_async(reg::FORMAT1, self.fmt1_byte()).await {
            self.mode = prev_mode;
            return Err(e);
        }
        if let Err(e) = self.write_reg_async(reg::FORMAT2, self.fmt2_byte()).await {
            self.mode = prev_mode;
            return Err(e);
        }

        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_exposure_raw_async(self.exposure_lines).await?;
        self.write_u16_be_async(reg::GAIN_HI, self.again).await?;
        self.write_dgain_raw_async(self.dgain).await?;
        self.write_reg_async(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())
            .await?;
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
        self.dgain = DGAIN_MIN;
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
        let max_exp = clamped.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        let new_exp = self.exposure_lines.min(max_exp);
        if new_exp != self.exposure_lines {
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_START)
                .await?;
            self.write_u16_be_async(reg::TIMING_VTS_HI, clamped).await?;
            self.write_exposure_raw_async(new_exp).await?;
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_END)
                .await?;
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_LAUNCH)
                .await?;
            self.vts = clamped;
            self.exposure_lines = new_exp;
        } else {
            self.write_u16_be_async(reg::TIMING_VTS_HI, clamped).await?;
            self.vts = clamped;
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

    /// Async twin of [`set_analog_gain_reg`](Self::set_analog_gain_reg).
    pub async fn set_analog_gain_reg_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16_be_async(reg::GAIN_HI, clamped).await?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_digital_gain_reg`](Self::set_digital_gain_reg).
    pub async fn set_digital_gain_reg_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_dgain_raw_async(clamped).await?;
        self.dgain = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analog_gain_reg_async(gain_q8_to_analog_reg(gain_q8))
            .await
    }

    /// Async twin of [`set_exposure_and_gains_grouped`](Self::set_exposure_and_gains_grouped).
    pub async fn set_exposure_and_gains_grouped_async(
        &mut self,
        lines: u16,
        again: u16,
        dgain: u16,
    ) -> Result<(u16, u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let ag = again.clamp(AGAIN_MIN, AGAIN_MAX);
        let dg = dgain.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_START)
            .await?;
        self.write_exposure_raw_async(exp).await?;
        self.write_u16_be_async(reg::GAIN_HI, ag).await?;
        self.write_dgain_raw_async(dg).await?;
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_END)
            .await?;
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_HOLD_LAUNCH)
            .await?;
        self.exposure_lines = exp;
        self.again = ag;
        self.dgain = dg;
        Ok((exp, ag, dg))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg_async(reg::FORMAT2, self.fmt2_byte()).await {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg_async(reg::FORMAT1, self.fmt1_byte()).await {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let prev_h = self.hflip;
        let prev_v = self.vflip;
        let prev_fmt1 = self.fmt1_byte();
        self.hflip = hflip;
        self.vflip = vflip;
        if let Err(e) = self.write_reg_async(reg::FORMAT1, self.fmt1_byte()).await {
            self.hflip = prev_h;
            self.vflip = prev_v;
            return Err(e);
        }
        if let Err(e) = self.write_reg_async(reg::FORMAT2, self.fmt2_byte()).await {
            let _ = self.write_reg_async(reg::FORMAT1, prev_fmt1).await;
            self.hflip = prev_h;
            self.vflip = prev_v;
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

    async fn write_dgain_raw_async(&mut self, code: u16) -> Result<()> {
        let masked = code & 0x0FFF;
        self.write_u16_be_async(reg::MWB_RED_GAIN_HI, masked)
            .await?;
        self.write_u16_be_async(reg::MWB_GREEN_GAIN_HI, masked)
            .await?;
        self.write_u16_be_async(reg::MWB_BLUE_GAIN_HI, masked).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov13850<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov13850::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov13850::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov13850::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov13850::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov13850::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov13850::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov13850::set_vflip_async(self, flip).await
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
        let full4 = Mode::Full4224x3136Fps15.info();
        assert_eq!(full4.default_fps_x10(), 150);
        assert_eq!(full4.vts_for_fps_x10(0), None);
        // 4800 / 240 MHz = 20 us/line -> 500 lines = 10_000 us EXACT.
        assert_eq!(full4.lines_to_exposure_us(500), 10_000);
        assert_eq!(full4.exposure_us_to_lines(10_000), 500);

        let full2 = Mode::Full4224x3136Fps15.info_for_lanes(MipiLanes::Two);
        assert_eq!(full2.default_fps_x10(), 75);
        assert_eq!(full2.lines_to_exposure_us(500), 20_000);

        let uhd30 = Mode::Uhd3840x2160Fps30.info();
        assert_eq!(uhd30.default_fps_x10(), 300);
        // 3600 / 240 MHz = 15 us/line -> 1000 lines = 15_000 us EXACT.
        assert_eq!(uhd30.lines_to_exposure_us(1_000), 15_000);
        assert_eq!(uhd30.exposure_us_to_lines(15_000), 1_000);

        let hd60 = Mode::Hd1920x1080Fps60.info();
        assert_eq!(hd60.default_fps_x10(), 600);

        let hd120 = Mode::Hd1280x720Fps120.info();
        assert_eq!(hd120.default_fps_x10(), 1_200);
        assert_eq!(
            Mode::Hd1280x720Fps120
                .info_for_lanes(MipiLanes::Two)
                .default_fps_x10(),
            600
        );

        // 1/16x analog & 1/1024x digital gain math.
        assert_eq!(gain_q8_to_analog_reg(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_analog_reg(256), 16);
        assert_eq!(gain_q8_to_analog_reg(512), 32);
        assert_eq!(gain_q8_to_analog_reg(u16::MAX), AGAIN_MAX);
        assert_eq!(analog_reg_to_gain_q8(16), 256);
        assert_eq!(analog_reg_to_gain_q8(32), 512);
        assert_eq!(gain_q8_to_digital_reg(256), DGAIN_MIN);
        assert_eq!(gain_q8_to_digital_reg(512), 0x0800);
        assert_eq!(gain_q8_to_digital_reg(u16::MAX), DGAIN_MAX);

        assert_eq!(pack_exposure_lines(0x0321), [0x00, 0x32, 0x10]);
    }
}
