//! Generic, board-agnostic onsemi AR0234CS 2.3 MP (`1920x1200`) 120 FPS color / monochrome
//! global-shutter MIPI-CSI CMOS image sensor driver over I2C (`0x10` / `0x18`, 16-bit big-endian
//! register addresses and 16-bit big-endian register values).
//!
//! Status: `untested on board`.
//!
//! Supports `1920x1200 @ 60 FPS`, `1920x1080 @ 60 FPS`, `1920x1080 @ 120 FPS`, and cropped
//! `1280x720 @ 120 FPS` modes across 2-lane and 4-lane MIPI-CSI profiles and color/monochrome
//! silicon variants, plus caller-supplied board-specific PLL/PHY tables via
//! [`Ar0234::init_with_table`]. All exposure, `FRAME_LENGTH_LINES` (`VTS`), frame-rate, and
//! coarse/fine analog + digital gain conversions use pure 32-bit chunked integer arithmetic with
//! zero floating-point codegen, zero `__udivdi3`, and zero steady-state heap allocations.
//! Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, 16-bit big-endian word layout, `CHIP_VERSION` (`0x3000` = `0x0A56`),
//! `FRAME_LENGTH_LINES` (`0x300A`), `LINE_LENGTH_PCK` (`0x300C`), `COARSE_INTEGRATION_TIME`
//! (`0x3012`), `RESET_REGISTER` (`0x301A`), `GROUPED_PARAMETER_HOLD` (`0x3022`), `READ_MODE`
//! (`0x3040`), `GLOBAL_GAIN` (`0x305E`), `ANALOG_GAIN` (`0x3060`), `TEST_PATTERN_MODE` (`0x3070`),
//! `DATA_FORMAT_BITS` (`0x31AC`), and `SERIAL_FORMAT` (`0x31AE`) are transcribed from the onsemi
//! AR0234CS datasheet / register reference and open-source Linux V4L2 AR0234 drivers.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address (`SADDR` low; 8-bit `0x20`/`0x21`).
pub const DEFAULT_ADDRESS: u8 = 0x10;
/// Alternate 7-bit I2C address (`SADDR` high; 8-bit `0x30`/`0x31`).
pub const ALT_ADDRESS: u8 = 0x18;

/// Expected 16-bit `CHIP_VERSION` (`0x3000`) value for AR0234CS silicon.
pub const CHIP_ID: u16 = 0x0A56;

/// Full active pixel array width (1920).
pub const ARRAY_WIDTH: u16 = 1_920;
/// Full active pixel array height (1200).
pub const ARRAY_HEIGHT: u16 = 1_200;

/// Standard 60 FPS / 720p120 pixel clock in Hz (`180 MHz`).
pub const PIXEL_RATE_60FPS_HZ: u32 = 180_000_000;
/// High-speed 1080p120 pixel clock in Hz (`360 MHz`).
pub const PIXEL_RATE_120FPS_HZ: u32 = 360_000_000;

/// Maximum 16-bit vertical total size (`FRAME_LENGTH_LINES`, `0x300A`).
pub const VTS_MAX: u16 = 0xFFFF;
/// Minimum coarse integration time in whole lines (`0x3012`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `FRAME_LENGTH_LINES` and maximum `COARSE_INTEGRATION_TIME` (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Minimum `ANALOG_GAIN` register code (`0x0000` = `1.0x`).
pub const AGAIN_MIN: u16 = 0x0000;
/// Maximum `ANALOG_GAIN` register code (`0x0040` = `16.0x`; `coarse = 4, fine = 0`).
pub const AGAIN_MAX: u16 = 0x0040;

/// Minimum `GLOBAL_GAIN` digital gain code (`0x0080` = `1.0x` in `1/128x` steps).
pub const DGAIN_MIN: u16 = 0x0080;
/// Maximum `GLOBAL_GAIN` digital gain code (`0x07FF` = `15.99x`).
pub const DGAIN_MAX: u16 = 0x07FF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 20;

/// onsemi AR0234CS 16-bit register map (16-bit BE addresses and 16-bit BE values).
pub mod reg {
    /// Chip version / model ID (`0x0A56`).
    pub const CHIP_VERSION: u16 = 0x3000;
    /// Active readout Y start coordinate.
    pub const Y_ADDR_START: u16 = 0x3002;
    /// Active readout X start coordinate.
    pub const X_ADDR_START: u16 = 0x3004;
    /// Active readout Y end coordinate.
    pub const Y_ADDR_END: u16 = 0x3006;
    /// Active readout X end coordinate.
    pub const X_ADDR_END: u16 = 0x3008;
    /// Vertical total size (`FRAME_LENGTH_LINES`, VTS).
    pub const FRAME_LENGTH_LINES: u16 = 0x300A;
    /// Horizontal total size (`LINE_LENGTH_PCK`, HTS).
    pub const LINE_LENGTH_PCK: u16 = 0x300C;
    /// Coarse integration time in whole lines.
    pub const COARSE_INTEGRATION_TIME: u16 = 0x3012;
    /// Reset and stream-control register (`bit 0` reset, `bit 2` stream).
    pub const RESET_REGISTER: u16 = 0x301A;
    /// Grouped parameter hold (`0x0001` hold, `0x0000` release/apply).
    pub const GROUPED_PARAMETER_HOLD: u16 = 0x3022;
    /// Read mode (`bit 15` vflip, `bit 14` hflip).
    pub const READ_MODE: u16 = 0x3040;
    /// Digital global gain (`0x0080` = `1.0x`).
    pub const GLOBAL_GAIN: u16 = 0x305E;
    /// Coarse/fine analog gain (`bits [6:4]` coarse `0..=4`, `bits [3:0]` fine `0..=15`).
    pub const ANALOG_GAIN: u16 = 0x3060;
    /// Test pattern select (`0` off, `1` solid, `2` color bars, `3` fade bars, `256` walking 1s).
    pub const TEST_PATTERN_MODE: u16 = 0x3070;
    /// Horizontal odd pixel increment (`0x0001` full).
    pub const X_ODD_INC: u16 = 0x30A2;
    /// Vertical odd pixel increment (`0x0001` full).
    pub const Y_ODD_INC: u16 = 0x30A6;
    /// Data format bits (`0x0A0A` RAW10, `0x0808` RAW8).
    pub const DATA_FORMAT_BITS: u16 = 0x31AC;
    /// Serial interface format (`0x0202` 2-lane MIPI, `0x0204` 4-lane MIPI).
    pub const SERIAL_FORMAT: u16 = 0x31AE;

    /// `RESET_REGISTER` bit 0: assert software reset.
    pub const RESET_BIT: u16 = 1 << 0;
    /// `RESET_REGISTER` bit 2: streaming enable.
    pub const STREAM_BIT: u16 = 1 << 2;
    /// Standard `RESET_REGISTER` standby base (`RESTART_BAD | MASK_BAD | LOCK_REG`).
    pub const RESET_STANDBY_BASE: u16 = 0x0058;
    /// `READ_MODE` bit 15: vertical flip.
    pub const READ_MODE_VFLIP: u16 = 1 << 15;
    /// `READ_MODE` bit 14: horizontal mirror.
    pub const READ_MODE_HFLIP: u16 = 1 << 14;
}

/// One 16-bit register address / 16-bit value entry for initialization and mode tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal16 {
    /// 16-bit big-endian sensor register address.
    pub reg: u16,
    /// 16-bit big-endian register value.
    pub val: u16,
}

impl RegVal16 {
    /// Creates one 16-bit register-value entry.
    pub const fn new(reg: u16, val: u16) -> Self {
        Self { reg, val }
    }
}

/// Sensor color filter array variant (`AR0234CSSC` vs `AR0234CSSM`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Variant {
    /// Color Bayer global-shutter (`AR0234CSSC`).
    #[default]
    Color,
    /// Monochrome global-shutter (`AR0234CSSM`).
    Mono,
}

/// MIPI-CSI data lane profile (`reg::SERIAL_FORMAT`, `0x31AE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum LaneConfig {
    /// 2-lane MIPI-CSI (`0x0202`).
    #[default]
    TwoLane = 0x0202,
    /// 4-lane MIPI-CSI (`0x0204`).
    FourLane = 0x0204,
}

/// Pixel bit depth (`reg::DATA_FORMAT_BITS`, `0x31AC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum PixelDepth {
    /// 8-bit raw (`0x0808`).
    Raw8 = 0x0808,
    /// 10-bit raw (`0x0A0A`, native ADC depth).
    #[default]
    Raw10 = 0x0A0A,
}

/// Built-in global-shutter AR0234CS operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1920x1200` @ 60.0 FPS (`180 MHz` pixel rate, `HTS = 2400`, `VTS = 1250`).
    #[default]
    Full1920x1200Fps60,
    /// Cropped `1920x1080` @ 60.0 FPS (`180 MHz` pixel rate, `HTS = 2400`, `VTS = 1250`).
    Hd1080pFps60,
    /// High-speed `1920x1080` @ 120.0 FPS (`360 MHz` pixel rate, `HTS = 2400`, `VTS = 1250`).
    Hd1080pFps120,
    /// Cropped `1280x720` @ 120.0 FPS (`180 MHz` pixel rate, `HTS = 2000`, `VTS = 750`).
    Hd720pFps120,
}

impl Mode {
    /// Returns the mode's readout window and pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1920x1200Fps60 => ModeInfo {
                width: 1_920,
                height: 1_200,
                x_start: 8,
                x_end: 1_927,
                y_start: 8,
                y_end: 1_207,
                hts: 2_400,
                default_vts: 1_250,
                min_vts: 1_250,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
            },
            Self::Hd1080pFps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                x_start: 8,
                x_end: 1_927,
                y_start: 68,
                y_end: 1_147,
                hts: 2_400,
                default_vts: 1_250,
                min_vts: 1_130,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
            },
            Self::Hd1080pFps120 => ModeInfo {
                width: 1_920,
                height: 1_080,
                x_start: 8,
                x_end: 1_927,
                y_start: 68,
                y_end: 1_147,
                hts: 2_400,
                default_vts: 1_250,
                min_vts: 1_250,
                pixel_rate_hz: PIXEL_RATE_120FPS_HZ,
            },
            Self::Hd720pFps120 => ModeInfo {
                width: 1_280,
                height: 720,
                x_start: 328,
                x_end: 1_607,
                y_start: 248,
                y_end: 967,
                hts: 2_000,
                default_vts: 750,
                min_vts: 750,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
            },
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
    /// Readout `X_ADDR_START`.
    pub x_start: u16,
    /// Readout `X_ADDR_END`.
    pub x_end: u16,
    /// Readout `Y_ADDR_START`.
    pub y_start: u16,
    /// Readout `Y_ADDR_END`.
    pub y_end: u16,
    /// Horizontal total size (`LINE_LENGTH_PCK`, `HTS`).
    pub hts: u16,
    /// Default vertical total size (`FRAME_LENGTH_LINES`, `VTS`).
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VTS_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_60FPS_HZ {
            let num = (exposure_us as u64) * 180u64;
            div_u64_by_u16(num.saturating_add((self.hts as u64) / 2), self.hts)
        } else if self.pixel_rate_hz == PIXEL_RATE_120FPS_HZ {
            let num = (exposure_us as u64) * 360u64;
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_60FPS_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(90), 180)
        } else if self.pixel_rate_hz == PIXEL_RATE_120FPS_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(180), 360)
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

/// Built-in test pattern modes (`reg::TEST_PATTERN_MODE`, `0x3070`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum TestPattern {
    /// Normal sensor readout (`0`).
    #[default]
    Disabled = 0,
    /// Solid color (`1`).
    SolidColor = 1,
    /// 100% color bars (`2`).
    ColorBars = 2,
    /// Fade-to-gray color bars (`3`).
    FadeToGrayBars = 3,
    /// Walking 1s (`256`).
    WalkingOnes = 256,
}

/// Static sensor configuration for [`Ar0234::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x10` default, `0x18` alternate).
    pub address: u8,
    /// Color or monochrome sensor variant.
    pub variant: Variant,
    /// MIPI-CSI lane profile (`TwoLane` or `FourLane`).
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
            variant: Variant::Color,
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
            variant: Variant::Color,
            lanes: LaneConfig::TwoLane,
            depth: PixelDepth::Raw10,
            hflip: false,
            vflip: false,
        }
    }

    /// Selects color or monochrome silicon variant.
    pub const fn with_variant(mut self, variant: Variant) -> Self {
        self.variant = variant;
        self
    }

    /// Selects 2-lane or 4-lane MIPI-CSI output.
    pub const fn with_lanes(mut self, lanes: LaneConfig) -> Self {
        self.lanes = lanes;
        self
    }

    /// Selects output pixel bit depth.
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

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an onsemi
/// coarse/fine `ANALOG_GAIN` register code (`0x0000` = `1.0x` .. `0x0040` = `16.0x`).
///
/// Encoding: `gain = 2^coarse * (1 + fine/16)` where `coarse` is in bits `[6:4]` (`0..=4`) and
/// `fine` is in bits `[3:0]` (`0..=15`).
pub const fn gain_q8_to_analog_reg(gain_q8: u16) -> u16 {
    if gain_q8 <= 256 {
        return AGAIN_MIN;
    }
    if gain_q8 >= 4_096 {
        return AGAIN_MAX;
    }
    let mut coarse: u16 = 0;
    let mut base: u32 = 256;
    while coarse < 4 && (base << 1) <= (gain_q8 as u32) {
        coarse += 1;
        base <<= 1;
    }
    let rem = (gain_q8 as u32) - base;
    let fine = ((rem << 4) + (base >> 1)) / base;
    if fine >= 16 {
        if coarse >= 3 {
            AGAIN_MAX
        } else {
            (coarse + 1) << 4
        }
    } else {
        (coarse << 4) | (fine as u16)
    }
}

/// Converts an onsemi coarse/fine `ANALOG_GAIN` code (`0x0000..=0x0040`) back into Q8.8 (`256` = `1.0x`).
pub const fn analog_reg_to_gain_q8(code: u16) -> u16 {
    let clamped = if code > AGAIN_MAX { AGAIN_MAX } else { code };
    let coarse = (clamped >> 4) & 0x07;
    let fine = clamped & 0x0F;
    (16 + fine) << (coarse + 4)
}

/// Converts a Q8.8 digital gain multiplier (`256` = `1.0x`) into `GLOBAL_GAIN` (`0x0080..=0x07FF`, `1/128x`).
pub const fn gain_q8_to_digital_reg(gain_q8: u16) -> u16 {
    let raw = ((gain_q8 as u32) + 1) >> 1;
    if raw < DGAIN_MIN as u32 {
        DGAIN_MIN
    } else if raw > DGAIN_MAX as u32 {
        DGAIN_MAX
    } else {
        raw as u16
    }
}

/// Generic onsemi AR0234CS 2.3 MP global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Ar0234<I> {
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

impl<I> Ar0234<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1920x1200Fps60.info();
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

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x10`) with 2-lane RAW10 Color defaults.
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1920x1200Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                variant: Variant::Color,
                lanes: LaneConfig::TwoLane,
                depth: PixelDepth::Raw10,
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

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the configured silicon [`Variant`].
    pub const fn variant(&self) -> Variant {
        self.config.variant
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

    /// Returns the current vertical total size (`FRAME_LENGTH_LINES`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current coarse integration time in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `ANALOG_GAIN` register code (`0x0000..=0x0040`).
    pub const fn analog_gain_reg(&self) -> u16 {
        self.again
    }

    /// Returns the current `GLOBAL_GAIN` digital gain code (`0x0080..=0x07FF`).
    pub const fn digital_gain_reg(&self) -> u16 {
        self.dgain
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

    const fn read_mode_word(&self) -> u16 {
        let mut word = 0u16;
        if self.vflip {
            word |= reg::READ_MODE_VFLIP;
        }
        if self.hflip {
            word |= reg::READ_MODE_HFLIP;
        }
        word
    }
}

impl<I: I2c> Ar0234<I> {
    /// Reads the 16-bit big-endian `CHIP_VERSION` (`0x3000`) register.
    pub fn read_chip_id(&mut self) -> Result<u16> {
        self.read_reg16(reg::CHIP_VERSION)
    }

    /// Probes `CHIP_VERSION` (`0x3000`), returning `Status::NO_DEVICE` if not [`CHIP_ID`] (`0x0A56`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset via `RESET_REGISTER` (`0x301A`) and waits 20 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg16(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::RESET_BIT,
        )?;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, programs MIPI lane count, pixel depth, readout window, `HTS`/`VTS`,
    /// `READ_MODE`, exposure, analog/digital gain, and remains in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info();
        self.write_reg16(reg::SERIAL_FORMAT, self.config.lanes as u16)?;
        self.write_reg16(reg::DATA_FORMAT_BITS, self.config.depth as u16)?;
        self.write_reg16(reg::X_ADDR_START, info.x_start)?;
        self.write_reg16(reg::X_ADDR_END, info.x_end)?;
        self.write_reg16(reg::Y_ADDR_START, info.y_start)?;
        self.write_reg16(reg::Y_ADDR_END, info.y_end)?;
        self.write_reg16(reg::X_ODD_INC, 0x0001)?;
        self.write_reg16(reg::Y_ODD_INC, 0x0001)?;
        self.write_reg16(reg::LINE_LENGTH_PCK, info.hts)?;
        self.write_reg16(reg::FRAME_LENGTH_LINES, info.default_vts)?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_reg16(reg::READ_MODE, self.read_mode_word())?;
        self.write_reg16(reg::COARSE_INTEGRATION_TIME, self.exposure_lines)?;
        self.write_reg16(reg::ANALOG_GAIN, self.again)?;
        self.write_reg16(reg::GLOBAL_GAIN, self.dgain)?;
        self.write_reg16(reg::TEST_PATTERN_MODE, TestPattern::Disabled as u16)?;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied 16-bit register table verbatim, and records `mode`.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal16],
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

    /// Starts MIPI-CSI streaming (`RESET_REGISTER |= STREAM_BIT`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg16(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::STREAM_BIT,
        )?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming into standby (`RESET_REGISTER = RESET_STANDBY_BASE`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg16(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`FRAME_LENGTH_LINES`), clamped to `[mode.min_vts, VTS_MAX]`,
    /// re-clamping exposure if needed.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_reg16(reg::FRAME_LENGTH_LINES, clamped)?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_reg16(reg::COARSE_INTEGRATION_TIME, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts `FRAME_LENGTH_LINES` for target `fps_x10` (`Hz * 10`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets `COARSE_INTEGRATION_TIME` in whole lines, clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_reg16(reg::COARSE_INTEGRATION_TIME, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets coarse/fine `ANALOG_GAIN` register code (`0x0000..=0x0040`, clamped).
    pub fn set_analog_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.min(AGAIN_MAX);
        self.write_reg16(reg::ANALOG_GAIN, clamped)?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Sets `GLOBAL_GAIN` digital gain register code (`0x0080..=0x07FF`, clamped).
    pub fn set_digital_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg16(reg::GLOBAL_GAIN, clamped)?;
        self.dgain = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 (`256` = `1.0x`), returning the `ANALOG_GAIN` code applied.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analog_gain_reg(gain_q8_to_analog_reg(gain_q8))
    }

    /// Atomically updates exposure, analog gain, and digital gain via `GROUPED_PARAMETER_HOLD` (`0x3022`).
    pub fn set_exposure_and_gains_grouped(
        &mut self,
        lines: u16,
        again: u16,
        dgain: u16,
    ) -> Result<(u16, u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let ag = again.min(AGAIN_MAX);
        let dg = dgain.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg16(reg::GROUPED_PARAMETER_HOLD, 0x0001)?;
        self.write_reg16(reg::COARSE_INTEGRATION_TIME, exp)?;
        self.write_reg16(reg::ANALOG_GAIN, ag)?;
        self.write_reg16(reg::GLOBAL_GAIN, dg)?;
        self.write_reg16(reg::GROUPED_PARAMETER_HOLD, 0x0000)?;
        self.exposure_lines = exp;
        self.again = ag;
        self.dgain = dg;
        Ok((exp, ag, dg))
    }

    /// Enables or disables horizontal mirror (`READ_MODE` bit 14) with rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg16(reg::READ_MODE, self.read_mode_word()) {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables vertical flip (`READ_MODE` bit 15) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg16(reg::READ_MODE, self.read_mode_word()) {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables the built-in test pattern generator (`TEST_PATTERN_MODE`, `0x3070`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg16(reg::TEST_PATTERN_MODE, pattern as u16)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 16-bit big-endian value from 16-bit big-endian `register`.
    pub fn read_reg16(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Writes one 16-bit big-endian `value` to 16-bit big-endian `register`.
    pub fn write_reg16(&mut self, register: u16, value: u16) -> Result<()> {
        let [rhi, rlo] = register.to_be_bytes();
        let [vhi, vlo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[rhi, rlo, vhi, vlo])
            .map_err(i2c_status)
    }

    /// Replays a slice of 16-bit register writes in order.
    pub fn write_table(&mut self, table: &[RegVal16]) -> Result<()> {
        for entry in table {
            self.write_reg16(entry.reg, entry.val)?;
        }
        Ok(())
    }
}

impl<I: I2c> CameraControl for Ar0234<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ar0234::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ar0234::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ar0234::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ar0234::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ar0234::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ar0234::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ar0234::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ar0234<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        self.read_reg16_async(reg::CHIP_VERSION).await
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
        self.write_reg16_async(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::RESET_BIT,
        )
        .await?;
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
        let info = mode.info();
        self.write_reg16_async(reg::SERIAL_FORMAT, self.config.lanes as u16)
            .await?;
        self.write_reg16_async(reg::DATA_FORMAT_BITS, self.config.depth as u16)
            .await?;
        self.write_reg16_async(reg::X_ADDR_START, info.x_start)
            .await?;
        self.write_reg16_async(reg::X_ADDR_END, info.x_end).await?;
        self.write_reg16_async(reg::Y_ADDR_START, info.y_start)
            .await?;
        self.write_reg16_async(reg::Y_ADDR_END, info.y_end).await?;
        self.write_reg16_async(reg::X_ODD_INC, 0x0001).await?;
        self.write_reg16_async(reg::Y_ODD_INC, 0x0001).await?;
        self.write_reg16_async(reg::LINE_LENGTH_PCK, info.hts)
            .await?;
        self.write_reg16_async(reg::FRAME_LENGTH_LINES, info.default_vts)
            .await?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_reg16_async(reg::READ_MODE, self.read_mode_word())
            .await?;
        self.write_reg16_async(reg::COARSE_INTEGRATION_TIME, self.exposure_lines)
            .await?;
        self.write_reg16_async(reg::ANALOG_GAIN, self.again).await?;
        self.write_reg16_async(reg::GLOBAL_GAIN, self.dgain).await?;
        self.write_reg16_async(reg::TEST_PATTERN_MODE, TestPattern::Disabled as u16)
            .await?;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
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
        self.write_reg16_async(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::STREAM_BIT,
        )
        .await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg16_async(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_reg16_async(reg::FRAME_LENGTH_LINES, clamped)
            .await?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_reg16_async(reg::COARSE_INTEGRATION_TIME, exp)
                .await?;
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
        self.write_reg16_async(reg::COARSE_INTEGRATION_TIME, clamped)
            .await?;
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
        let clamped = code.min(AGAIN_MAX);
        self.write_reg16_async(reg::ANALOG_GAIN, clamped).await?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_digital_gain_reg`](Self::set_digital_gain_reg).
    pub async fn set_digital_gain_reg_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg16_async(reg::GLOBAL_GAIN, clamped).await?;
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
        let ag = again.min(AGAIN_MAX);
        let dg = dgain.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg16_async(reg::GROUPED_PARAMETER_HOLD, 0x0001)
            .await?;
        self.write_reg16_async(reg::COARSE_INTEGRATION_TIME, exp)
            .await?;
        self.write_reg16_async(reg::ANALOG_GAIN, ag).await?;
        self.write_reg16_async(reg::GLOBAL_GAIN, dg).await?;
        self.write_reg16_async(reg::GROUPED_PARAMETER_HOLD, 0x0000)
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
        if let Err(e) = self
            .write_reg16_async(reg::READ_MODE, self.read_mode_word())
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
            .write_reg16_async(reg::READ_MODE, self.read_mode_word())
            .await
        {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg16_async(reg::TEST_PATTERN_MODE, pattern as u16)
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_reg16`](Self::read_reg16).
    pub async fn read_reg16_async(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Async twin of [`write_reg16`](Self::write_reg16).
    pub async fn write_reg16_async(&mut self, register: u16, value: u16) -> Result<()> {
        let [rhi, rlo] = register.to_be_bytes();
        let [vhi, vlo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[rhi, rlo, vhi, vlo])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`write_table`](Self::write_table).
    pub async fn write_table_async(&mut self, table: &[RegVal16]) -> Result<()> {
        for entry in table {
            self.write_reg16_async(entry.reg, entry.val).await?;
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ar0234<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ar0234::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ar0234::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ar0234::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ar0234::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ar0234::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ar0234::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ar0234::set_vflip_async(self, flip).await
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
        let full = Mode::Full1920x1200Fps60.info();
        assert_eq!(full.max_fps_x10(), 600);
        assert_eq!(full.vts_for_fps_x10(300), Some(2_500));
        assert_eq!(full.frame_rate_hz_x10(2_500), 300);
        assert_eq!(full.vts_for_fps_x10(0), None);
        assert_eq!(full.lines_to_exposure_us(300), 4_000);
        assert_eq!(full.exposure_us_to_lines(4_000), 300);

        let hd60 = Mode::Hd1080pFps60.info();
        assert_eq!(hd60.frame_rate_hz_x10(hd60.default_vts), 600);

        let hd120 = Mode::Hd1080pFps120.info();
        assert_eq!(hd120.max_fps_x10(), 1_200);
        assert_eq!(hd120.lines_to_exposure_us(600), 4_000);
        assert_eq!(hd120.exposure_us_to_lines(4_000), 600);

        let hd720 = Mode::Hd720pFps120.info();
        assert_eq!(hd720.max_fps_x10(), 1_200);
        assert_eq!(hd720.lines_to_exposure_us(360), 4_000);
        assert_eq!(hd720.exposure_us_to_lines(4_000), 360);

        // Coarse/fine analog gain encoding.
        assert_eq!(gain_q8_to_analog_reg(0), AGAIN_MIN);
        assert_eq!(gain_q8_to_analog_reg(256), 0x0000); // 1.0x
        assert_eq!(gain_q8_to_analog_reg(512), 0x0010); // 2.0x
        assert_eq!(gain_q8_to_analog_reg(1_024), 0x0020); // 4.0x
        assert_eq!(gain_q8_to_analog_reg(4_096), AGAIN_MAX); // 16.0x
        assert_eq!(analog_reg_to_gain_q8(0x0000), 256);
        assert_eq!(analog_reg_to_gain_q8(0x0010), 512);
        assert_eq!(analog_reg_to_gain_q8(0x0040), 4_096);

        // Digital global gain encoding.
        assert_eq!(gain_q8_to_digital_reg(256), DGAIN_MIN); // 1.0x
        assert_eq!(gain_q8_to_digital_reg(512), 0x0100); // 2.0x
        assert_eq!(gain_q8_to_digital_reg(u16::MAX), DGAIN_MAX);
    }
}
