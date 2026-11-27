//! Generic, board-agnostic Sony IMX415 4K 8.4 MP (`3864x2192`) STARVIS 2-lane / 4-lane MIPI-CSI
//! CMOS image sensor driver over I2C (`0x1A`, 16-bit big-endian register addresses with
//! little-endian multi-byte register fields).
//!
//! Status: `untested on board`.
//!
//! Supports full-resolution 4K `3864x2192 @ 30 FPS` (`Uhd3864x2192Fps30`), 4-lane 4K
//! `3864x2192 @ 60 FPS` (`Uhd3864x2192Fps60`, rejecting 2-lane configs with
//! `Status::NOT_SUPPORTED`), and windowed `1920x1080 @ 60 FPS` (`Hd1920x1080Fps60`) modes in
//! RAW10 or RAW12, plus caller-supplied board register tables via [`Imx415::init_with_table`].
//! All `VMAX`/`SHR0` exposure, frame-rate, and `0.0..=72.0 dB` (`0.3 dB` step) gain calculations
//! use pure 32-bit integer arithmetic with zero floating-point codegen, zero `__udivdi3`, and
//! zero steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x3000..=0x3002`, `0x3022`, `0x3024..=0x3026`, `0x3028..=0x3029`,
//! `0x3030..=0x3032`, `0x3050..=0x3052`, `0x3090..=0x3091`, `0x30E2..=0x30E4`, `0x30E6`,
//! `0x30E8`, `0x3F12..=0x3F13`, `0x4001`), sensor ID (`SENSOR_INFO & 0x0FFF == 0x0514`),
//! `74.25 MHz` internal timing clock (`HMAX = 1100/550`, `VMAX = 2250/1125`),
//! `SHR0 = VMAX - exposure_lines` with minimum `SHR0 = 8`, `0..=240` (`0.0..=72.0 dB`) gain in
//! `0.3 dB` steps, `REGHOLD` atomic updates, `REVERSE` flip control, and TPG layout are
//! transcribed from Linux mainline `drivers/media/i2c/imx415.c` and the Sony IMX415 datasheet.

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

/// Default 7-bit I2C address of the Sony IMX415 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;

/// Expected 12-bit sensor ID read from `SENSOR_INFO` (`0x3F12..=0x3F13` LE `& 0x0FFF`).
pub const CHIP_ID: u16 = 0x0514;
/// Mask applied to 16-bit LE `SENSOR_INFO` to isolate the 12-bit chip ID.
pub const SENSOR_INFO_MASK: u16 = 0x0FFF;

/// Full active pixel array width (3864).
pub const ARRAY_WIDTH: u16 = 3_864;
/// Full active pixel array height (2192).
pub const ARRAY_HEIGHT: u16 = 2_192;

/// Nominal internal timing clock in Hz (`74.25 MHz = 250_000 * 297`, Linux `imx415.c`).
pub const PIXEL_RATE_HZ: u32 = 74_250_000;

/// Maximum 16-bit `VMAX` supported by integer timing helpers (20-bit hardware max `0xFFFFF`).
pub const VMAX_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure (Linux `imx415.c`: `4`).
pub const EXPOSURE_MIN: u16 = 4;
/// Minimum valid shutter register value (`SHR0 = VMAX - exposure_lines >= 8`, Linux `imx415.c`).
pub const SHR0_MIN: u16 = 8;
/// Required margin between `VMAX` and maximum exposure (`exposure <= VMAX - 8`).
pub const EXPOSURE_MARGIN: u16 = SHR0_MIN;

/// Maximum gain register code (`240` = `72.0 dB` in `0.3 dB` steps).
pub const GAIN_MAX_0P3DB: u8 = 240;

/// Standby-exit settle delay in milliseconds.
const STANDBY_WAIT_MS: u32 = 5;

/// Sony IMX415 16-bit register map (multi-byte fields are LITTLE-ENDIAN; Linux `imx415.c`).
pub mod reg {
    /// Mode / standby control (`0x00` operating, `0x01` standby).
    pub const MODE: u16 = 0x3000;
    /// Register hold (`0x01` hold, `0x00` release/apply atomically on next frame).
    pub const REGHOLD: u16 = 0x3001;
    /// Master mode start/stop (`0x00` master operating, `0x01` master stop).
    pub const XMSTA: u16 = 0x3002;
    /// Readout window mode (`0x00` all-pixel 4K, `0x04` window crop 1080p).
    pub const WINMODE: u16 = 0x3022;
    /// Vertical frame length (`VMAX`) 20-bit LE (`0x3024..=0x3026`).
    pub const VMAX_LO: u16 = 0x3024;
    /// Horizontal line length (`HMAX`) 16-bit LE (`0x3028..=0x3029`).
    pub const HMAX_LO: u16 = 0x3028;
    /// Image flip control (`bit 0` HREVERSE, `bit 1` VREVERSE).
    pub const REVERSE: u16 = 0x3030;
    /// ADC bit depth (`0x00` RAW10, `0x01` RAW12).
    pub const ADBIT: u16 = 0x3031;
    /// MIPI output bit depth (`0x00` RAW10, `0x01` RAW12).
    pub const MDBIT: u16 = 0x3032;
    /// Shutter integration offset (`SHR0 = VMAX - exposure_lines`) 20-bit LE (`0x3050..=0x3052`).
    pub const SHR0_LO: u16 = 0x3050;
    /// Conversion-gain group 0 gain 16-bit LE (`0..=240` = `0.0..=72.0 dB`, `0x3090..=0x3091`).
    pub const GAIN_PCG_0_LO: u16 = 0x3090;
    /// Black level offset 16-bit LE (`0x0032` = 50 for RAW10, `0x00C8` = 200 for RAW12).
    pub const BLKLEVEL_LO: u16 = 0x30E2;
    /// Test pattern generator enable (`0x00` disabled, `0x01` enabled).
    pub const TPG_EN_DUOUT: u16 = 0x30E4;
    /// Test pattern generator mode select (`0..=11`).
    pub const TPG_PATSEL_DUOUT: u16 = 0x30E6;
    /// Test pattern color bar width (`0x11` default).
    pub const TPG_COLORWIDTH: u16 = 0x30E8;
    /// Sensor information / chip ID 16-bit LE (`0x3F12..=0x3F13`; `& 0x0FFF == 0x0514`).
    pub const SENSOR_INFO_LO: u16 = 0x3F12;
    /// MIPI CSI-2 lane mode (`0x01` = 2-lane, `0x03` = 4-lane).
    pub const LANEMODE: u16 = 0x4001;

    /// `WINMODE` value for all-pixel 4K readout (`0x00`).
    pub const WINMODE_ALL_PIXEL: u8 = 0x00;
    /// `WINMODE` value for cropped 1080p readout (`0x04`).
    pub const WINMODE_WINDOW_CROP: u8 = 0x04;
    /// `REVERSE` bit 0: horizontal mirror.
    pub const REVERSE_HFLIP: u8 = 0x01;
    /// `REVERSE` bit 1: vertical flip.
    pub const REVERSE_VFLIP: u8 = 0x02;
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

/// MIPI-CSI data-lane profile (`reg::LANEMODE` `0x4001`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneConfig {
    /// 2-lane MIPI-CSI (`0x01`).
    TwoLane,
    /// 4-lane MIPI-CSI (`0x03`).
    #[default]
    FourLane,
}

impl LaneConfig {
    /// Active data-lane count (`2` or `4`).
    pub const fn count(self) -> u8 {
        match self {
            Self::TwoLane => 2,
            Self::FourLane => 4,
        }
    }

    const fn reg_code(self) -> u8 {
        match self {
            Self::TwoLane => 0x01,
            Self::FourLane => 0x03,
        }
    }
}

/// ADC / CSI output bit depth (`reg::ADBIT`, `reg::MDBIT`, `reg::BLKLEVEL_LO`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitDepth {
    /// 10-bit RAW10 (`ADBIT = 0x00`, `MDBIT = 0x00`, `BLKLEVEL = 50`).
    #[default]
    Raw10,
    /// 12-bit RAW12 (`ADBIT = 0x01`, `MDBIT = 0x01`, `BLKLEVEL = 200`).
    Raw12,
}

impl BitDepth {
    const fn reg_code(self) -> u8 {
        match self {
            Self::Raw10 => 0x00,
            Self::Raw12 => 0x01,
        }
    }

    const fn blklevel(self) -> u16 {
        match self {
            Self::Raw10 => 0x0032,
            Self::Raw12 => 0x00C8,
        }
    }
}

/// Built-in Sony IMX415 4K STARVIS readout modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 4K `3864 x 2192` @ 30.0 FPS (`HMAX = 1100`, `VMAX = 2250`, 2-lane or 4-lane).
    #[default]
    Uhd3864x2192Fps30,
    /// Full 4K `3864 x 2192` @ 60.0 FPS (`HMAX = 550`, `VMAX = 2250`, requires 4-lane MIPI).
    Uhd3864x2192Fps60,
    /// Windowed Full HD `1920 x 1080` @ 60.0 FPS (`HMAX = 1100`, `VMAX = 1125`, 2-lane or 4-lane).
    Hd1920x1080Fps60,
}

impl Mode {
    /// Returns `true` when this mode requires 4-lane MIPI-CSI bandwidth.
    pub const fn requires_four_lanes(self) -> bool {
        matches!(self, Self::Uhd3864x2192Fps60)
    }

    /// Returns the mode's readout geometry and `74.25 MHz` timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Uhd3864x2192Fps30 => ModeInfo {
                width: 3_864,
                height: 2_192,
                hmax: 1_100,
                default_vmax: 2_250,
                min_vmax: 2_250,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode: reg::WINMODE_ALL_PIXEL,
            },
            Self::Uhd3864x2192Fps60 => ModeInfo {
                width: 3_864,
                height: 2_192,
                hmax: 550,
                default_vmax: 2_250,
                min_vmax: 2_250,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode: reg::WINMODE_ALL_PIXEL,
            },
            Self::Hd1920x1080Fps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hmax: 1_100,
                default_vmax: 1_125,
                min_vmax: 1_125,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode: reg::WINMODE_WINDOW_CROP,
            },
        }
    }
}

/// Active mode geometry and timing metadata used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Horizontal line length (`HMAX`) in timing clocks.
    pub hmax: u16,
    /// Default vertical frame length (`VMAX`) in lines.
    pub default_vmax: u16,
    /// Minimum safe `VMAX` in lines.
    pub min_vmax: u16,
    /// Internal timing clock in Hz (`74_250_000` default).
    pub pixel_rate_hz: u32,
    /// Value written to `reg::WINMODE` (`0x3022`).
    pub winmode: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VMAX_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hmax == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_HZ && self.hmax <= (u16::MAX / 4) {
            let denom = self.hmax * 4;
            let num = (exposure_us as u64) * 297u64;
            div_u64_by_u16(num.saturating_add((denom as u64) / 2), denom)
        } else {
            let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
            let denom = (self.hmax as u64) * 1_000_000u64;
            div_u64_by_u16(
                div_u64_by_1_000_000(num.saturating_add(denom / 2)),
                self.hmax,
            )
        };
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > VMAX_MAX as u64 {
            VMAX_MAX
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
            let num = (lines as u64) * (self.hmax as u64) * 4u64;
            div_u64_by_u16(num.saturating_add(148), 297)
        } else {
            let num = (lines as u64) * (self.hmax as u64) * 1_000_000u64;
            div_u64_fallback(num.saturating_add(rate / 2), rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for `vmax`.
    pub const fn frame_rate_hz_x10(self, vmax: u16) -> u32 {
        let denom = (self.hmax as u64) * (vmax as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(
            div_u64_by_u16(num.saturating_add(denom / 2), self.hmax),
            vmax,
        );
        if hz_x10 > u32::MAX as u64 {
            u32::MAX
        } else {
            hz_x10 as u32
        }
    }

    /// Nominal frame rate in tenths of a hertz at [`default_vmax`](Self::default_vmax).
    pub const fn default_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.default_vmax)
    }

    /// Maximum achievable frame rate in tenths of a hertz at [`min_vmax`](Self::min_vmax).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vmax)
    }

    /// Computes `VMAX` for target `fps_x10` (`Hz * 10`), clamped to `[min_vmax, VMAX_MAX]`.
    pub const fn vmax_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
        if fps_x10 == 0 || self.hmax == 0 {
            return None;
        }
        let denom = (self.hmax as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), self.hmax);
        let vmax = if fps_x10 <= u16::MAX as u32 {
            div_u64_by_u16(step1, fps_x10 as u16)
        } else {
            div_u64_fallback(step1, fps_x10 as u64)
        };
        let min = self.min_vmax as u64;
        let max = VMAX_MAX as u64;
        if vmax < min {
            Some(self.min_vmax)
        } else if vmax > max {
            Some(VMAX_MAX)
        } else {
            Some(vmax as u16)
        }
    }
}

/// Built-in IMX415 test pattern generator modes (`reg::TPG_EN_DUOUT` `0x30E4` /
/// `reg::TPG_PATSEL_DUOUT` `0x30E6`, Linux `imx415.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout (`TPG_EN_DUOUT = 0x00`).
    #[default]
    Disabled,
    /// All-zero black frame (`PATSEL = 0`).
    AllZero,
    /// All-one white frame (`PATSEL = 1`).
    AllFull,
    /// Alternating `0x555` / `0xAAA` toggle (`PATSEL = 4`).
    Toggle555Aaa,
    /// Alternating `0x000` / `0xFFF` toggle (`PATSEL = 8`).
    ToggleBlackWhite,
    /// Horizontal color bars (`PATSEL = 10`).
    HorizontalColorBars,
    /// Vertical color bars (`PATSEL = 11`).
    VerticalColorBars,
}

impl TestPattern {
    const fn mode_code(self) -> Option<u8> {
        match self {
            Self::Disabled => None,
            Self::AllZero => Some(0),
            Self::AllFull => Some(1),
            Self::Toggle555Aaa => Some(4),
            Self::ToggleBlackWhite => Some(8),
            Self::HorizontalColorBars => Some(10),
            Self::VerticalColorBars => Some(11),
        }
    }
}

/// Static sensor configuration for [`Imx415::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default).
    pub address: u8,
    /// MIPI-CSI lane profile (`TwoLane` or `FourLane`).
    pub lanes: LaneConfig,
    /// ADC / CSI output bit depth (`Raw10` or `Raw12`).
    pub bit_depth: BitDepth,
    /// Initial horizontal mirror state.
    pub hflip: bool,
    /// Initial vertical flip state.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            lanes: LaneConfig::FourLane,
            bit_depth: BitDepth::Raw10,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address`, 4-lane MIPI, and RAW10 defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: LaneConfig::FourLane,
            bit_depth: BitDepth::Raw10,
            hflip: false,
            vflip: false,
        }
    }

    /// Selects 2-lane or 4-lane MIPI-CSI output.
    pub const fn with_lanes(mut self, lanes: LaneConfig) -> Self {
        self.lanes = lanes;
        self
    }

    /// Selects 10-bit or 12-bit RAW output.
    pub const fn with_bit_depth(mut self, bit_depth: BitDepth) -> Self {
        self.bit_depth = bit_depth;
        self
    }

    /// Sets initial horizontal mirror and vertical flip state.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an IMX415
/// `0.3 dB` gain register code (`0..=240` = `0.0..=72.0 dB`) using pure 32-bit integer arithmetic
/// and a 17-entry `20 * log10(1 + i/16)` table (zero floats).
pub const fn gain_q8_to_0p3db(gain_q8: u16) -> u8 {
    const FINE_DB_X100: [u32; 17] = [
        0, 53, 102, 149, 194, 236, 277, 315, 352, 388, 422, 454, 486, 517, 546, 575, 602,
    ];
    if gain_q8 <= 256 {
        return 0;
    }
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while (base << 1) <= (gain_q8 as u32) {
        oct += 1;
        base <<= 1;
    }
    let rem = (gain_q8 as u32) - base;
    let idx = (((rem << 4) + (base >> 1)) / base) as usize;
    let db_x100 = oct * 602 + FINE_DB_X100[idx];
    let steps = (db_x100 + 15) / 30;
    if steps > GAIN_MAX_0P3DB as u32 {
        GAIN_MAX_0P3DB
    } else {
        steps as u8
    }
}

/// Returns gain in tenths of a decibel (`0..=720`, e.g. `240` -> `720` = `72.0 dB`).
pub const fn gain_reg_to_db_x10(code: u8) -> u16 {
    let clamped = if code > GAIN_MAX_0P3DB {
        GAIN_MAX_0P3DB
    } else {
        code
    };
    (clamped as u16) * 3
}

/// Computes Sony IMX415 `SHR0 = vmax - exposure_lines` (clamped so `SHR0 >= SHR0_MIN`).
pub const fn exposure_lines_to_shr0(vmax: u16, exposure_lines: u16) -> u16 {
    let max_exp = if vmax > EXPOSURE_MARGIN {
        vmax - EXPOSURE_MARGIN
    } else {
        EXPOSURE_MIN
    };
    let clamped = if exposure_lines < EXPOSURE_MIN {
        EXPOSURE_MIN
    } else if exposure_lines > max_exp {
        max_exp
    } else {
        exposure_lines
    };
    let shr0 = vmax.saturating_sub(clamped);
    if shr0 < SHR0_MIN { SHR0_MIN } else { shr0 }
}

/// Generic Sony IMX415 4K 8.4 MP STARVIS 2-lane / 4-lane MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Imx415<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    vmax: u16,
    exposure_lines: u16,
    gain_0p3db: u8,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Imx415<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Uhd3864x2192Fps30.info();
        Ok(Self {
            bus,
            config,
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
            gain_0p3db: 0,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a 4-lane RAW10 driver at [`DEFAULT_ADDRESS`] (`0x1A`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Uhd3864x2192Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                lanes: LaneConfig::FourLane,
                bit_depth: BitDepth::Raw10,
                hflip: false,
                vflip: false,
            },
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
            gain_0p3db: 0,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Active 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Configured MIPI-CSI lane profile.
    pub const fn lanes(&self) -> LaneConfig {
        self.config.lanes
    }

    /// Configured RAW10 / RAW12 output bit depth.
    pub const fn bit_depth(&self) -> BitDepth {
        self.config.bit_depth
    }

    /// Active mode geometry and timing metadata.
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Active vertical frame length (`VMAX`) in lines.
    pub const fn vmax(&self) -> u16 {
        self.vmax
    }

    /// Active whole-line exposure.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Active `0.3 dB` gain register code (`0..=240` = `0.0..=72.0 dB`).
    pub const fn gain_0p3db(&self) -> u8 {
        self.gain_0p3db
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
        let lim = self.vmax.saturating_sub(EXPOSURE_MARGIN);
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

    const fn reverse_byte(&self) -> u8 {
        let h = if self.hflip { reg::REVERSE_HFLIP } else { 0 };
        let v = if self.vflip { reg::REVERSE_VFLIP } else { 0 };
        h | v
    }
}

impl<I: I2c> Imx415<I> {
    /// Reads the 12-bit chip ID from `SENSOR_INFO` (`0x3F12..=0x3F13` LE `& 0x0FFF`, expected
    /// [`CHIP_ID`] `0x0514`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let lo = self.read_reg(reg::SENSOR_INFO_LO)?;
        let hi = self.read_reg(reg::SENSOR_INFO_LO + 1)?;
        Ok(u16::from_le_bytes([lo, hi]) & SENSOR_INFO_MASK)
    }

    /// Verifies that an IMX415 (`CHIP_ID == 0x0514`) responds on the bus.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Places the sensor in standby (`MODE = 0x01`, `XMSTA = 0x01`).
    pub fn enter_standby(&mut self) -> Result<()> {
        self.write_reg(reg::MODE, 0x01)?;
        self.write_reg(reg::XMSTA, 0x01)?;
        self.streaming = false;
        Ok(())
    }

    /// Probes, enters standby, configures lanes, RAW10/RAW12 depth, window, timing, flips,
    /// exposure, gain, and disables TPG, leaving the sensor in standby.
    ///
    /// Returns `Status::NOT_SUPPORTED` if `mode` requires 4-lane MIPI (`Uhd3864x2192Fps60`) and
    /// the driver was configured for [`LaneConfig::TwoLane`].
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        if mode.requires_four_lanes() && self.config.lanes == LaneConfig::TwoLane {
            return Err(Status::NOT_SUPPORTED);
        }
        self.probe()?;
        self.enter_standby()?;
        delay.delay_ms(STANDBY_WAIT_MS);

        let info = mode.info();
        self.write_reg(reg::LANEMODE, self.config.lanes.reg_code())?;
        self.write_reg(reg::ADBIT, self.config.bit_depth.reg_code())?;
        self.write_reg(reg::MDBIT, self.config.bit_depth.reg_code())?;
        self.write_u16_le(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())?;
        self.write_reg(reg::WINMODE, info.winmode)?;
        self.write_u16_le(reg::HMAX_LO, info.hmax)?;
        self.write_u20_le(reg::VMAX_LO, u32::from(info.default_vmax))?;
        self.write_reg(reg::REVERSE, self.reverse_byte())?;

        let exp = info
            .default_vmax
            .saturating_sub(EXPOSURE_MARGIN)
            .max(EXPOSURE_MIN);
        let shr0 = exposure_lines_to_shr0(info.default_vmax, exp);
        self.write_u20_le(reg::SHR0_LO, u32::from(shr0))?;
        self.write_u16_le(reg::GAIN_PCG_0_LO, 0)?;
        self.write_reg(reg::TPG_EN_DUOUT, 0x00)?;

        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = exp;
        self.gain_0p3db = 0;
        self.streaming = false;
        self.test_pattern = TestPattern::Disabled;
        Ok(())
    }

    /// Probes, enters standby, and replays a board-specific register table with matching `mode`
    /// metadata.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.enter_standby()?;
        delay.delay_ms(STANDBY_WAIT_MS);
        self.write_table(table)?;
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_0p3db = 0;
        self.streaming = false;
        Ok(())
    }

    /// Exits standby and starts MIPI streaming (`MODE = 0x00`, `XMSTA = 0x00`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE, 0x00)?;
        self.write_reg(reg::XMSTA, 0x00)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI streaming and enters standby (`MODE = 0x01`, `XMSTA = 0x01`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.enter_standby()
    }

    /// Updates `VMAX` clamped to `[mode.min_vmax, VMAX_MAX]` and updates `SHR0` atomically inside
    /// `REGHOLD` so frame length and shutter stay coherent.
    pub fn set_vmax(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        let max_exp = clamped.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        let new_exp = self.exposure_lines.min(max_exp);
        let shr0 = exposure_lines_to_shr0(clamped, new_exp);

        self.write_reg(reg::REGHOLD, 0x01)?;
        self.write_u20_le(reg::VMAX_LO, u32::from(clamped))?;
        self.write_u20_le(reg::SHR0_LO, u32::from(shr0))?;
        self.write_reg(reg::REGHOLD, 0x00)?;

        self.vmax = clamped;
        self.exposure_lines = new_exp;
        Ok(clamped)
    }

    /// Programs `VMAX` for target `fps_x10` (`Hz * 10`) and returns the achieved rate.
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target = self
            .mode
            .vmax_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vmax(target)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets whole-line exposure clamped to `[EXPOSURE_MIN, vmax - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shr0 = exposure_lines_to_shr0(self.vmax, clamped);
        self.write_u20_le(reg::SHR0_LO, u32::from(shr0))?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds and returns the applied whole-line count.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets `0.3 dB` gain register code clamped to `0..=240` (`0.0..=72.0 dB`).
    pub fn set_gain_0p3db(&mut self, code: u8) -> Result<u8> {
        let clamped = code.min(GAIN_MAX_0P3DB);
        self.write_u16_le(reg::GAIN_PCG_0_LO, u16::from(clamped))?;
        self.gain_0p3db = clamped;
        Ok(clamped)
    }

    /// Sets Q8.8 linear gain (`256` = `1.0x`) and returns the applied `0.3 dB` code (`0..=240`).
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let applied = self.set_gain_0p3db(gain_q8_to_0p3db(gain_q8))?;
        Ok(u16::from(applied))
    }

    /// Atomically updates `SHR0` and `GAIN_PCG_0` inside a `REGHOLD` (`0x3001`) transaction.
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_0p3db: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let shr0 = exposure_lines_to_shr0(self.vmax, exp);
        let gain = gain_0p3db.min(GAIN_MAX_0P3DB);

        self.write_reg(reg::REGHOLD, 0x01)?;
        self.write_u20_le(reg::SHR0_LO, u32::from(shr0))?;
        self.write_u16_le(reg::GAIN_PCG_0_LO, u16::from(gain))?;
        self.write_reg(reg::REGHOLD, 0x00)?;

        self.exposure_lines = exp;
        self.gain_0p3db = gain;
        Ok((exp, gain))
    }

    /// Updates horizontal mirror (`reg::REVERSE` `0x3030` bit 0) with shadow rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(flip, self.vflip)
    }

    /// Updates vertical flip (`reg::REVERSE` `0x3030` bit 1) with shadow rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(self.hflip, flip)
    }

    /// Atomically updates both horizontal mirror and vertical flip in `reg::REVERSE` (`0x3030`),
    /// rolling back cached state on bus error.
    pub fn set_flips(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let prev_h = self.hflip;
        let prev_v = self.vflip;
        self.hflip = hflip;
        self.vflip = vflip;
        if let Err(e) = self.write_reg(reg::REVERSE, self.reverse_byte()) {
            self.hflip = prev_h;
            self.vflip = prev_v;
            return Err(e);
        }
        Ok(())
    }

    /// Configures the built-in test pattern generator (`0x30E4`, `0x30E6`, `0x30E8`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        match pattern.mode_code() {
            None => {
                self.write_reg(reg::TPG_EN_DUOUT, 0x00)?;
            }
            Some(code) => {
                self.write_reg(reg::TPG_PATSEL_DUOUT, code)?;
                self.write_reg(reg::TPG_COLORWIDTH, 0x11)?;
                self.write_reg(reg::TPG_EN_DUOUT, 0x01)?;
            }
        }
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

    fn write_u16_le(&mut self, lo_register: u16, value: u16) -> Result<()> {
        let [b0, b1] = value.to_le_bytes();
        self.write_reg(lo_register, b0)?;
        self.write_reg(lo_register + 1, b1)
    }

    fn write_u20_le(&mut self, lo_register: u16, value: u32) -> Result<()> {
        let masked = value & 0x000F_FFFF;
        self.write_reg(lo_register, (masked & 0xFF) as u8)?;
        self.write_reg(lo_register + 1, ((masked >> 8) & 0xFF) as u8)?;
        self.write_reg(lo_register + 2, ((masked >> 16) & 0x0F) as u8)
    }
}

impl<I: I2c> CameraControl for Imx415<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx415::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx415::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx415::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx415::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx415::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx415::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx415::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx415<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let lo = self.read_reg_async(reg::SENSOR_INFO_LO).await?;
        let hi = self.read_reg_async(reg::SENSOR_INFO_LO + 1).await?;
        Ok(u16::from_le_bytes([lo, hi]) & SENSOR_INFO_MASK)
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`enter_standby`](Self::enter_standby).
    pub async fn enter_standby_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE, 0x01).await?;
        self.write_reg_async(reg::XMSTA, 0x01).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        if mode.requires_four_lanes() && self.config.lanes == LaneConfig::TwoLane {
            return Err(Status::NOT_SUPPORTED);
        }
        self.probe_async().await?;
        self.enter_standby_async().await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;

        let info = mode.info();
        self.write_reg_async(reg::LANEMODE, self.config.lanes.reg_code())
            .await?;
        self.write_reg_async(reg::ADBIT, self.config.bit_depth.reg_code())
            .await?;
        self.write_reg_async(reg::MDBIT, self.config.bit_depth.reg_code())
            .await?;
        self.write_u16_le_async(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())
            .await?;
        self.write_reg_async(reg::WINMODE, info.winmode).await?;
        self.write_u16_le_async(reg::HMAX_LO, info.hmax).await?;
        self.write_u20_le_async(reg::VMAX_LO, u32::from(info.default_vmax))
            .await?;
        self.write_reg_async(reg::REVERSE, self.reverse_byte())
            .await?;

        let exp = info
            .default_vmax
            .saturating_sub(EXPOSURE_MARGIN)
            .max(EXPOSURE_MIN);
        let shr0 = exposure_lines_to_shr0(info.default_vmax, exp);
        self.write_u20_le_async(reg::SHR0_LO, u32::from(shr0))
            .await?;
        self.write_u16_le_async(reg::GAIN_PCG_0_LO, 0).await?;
        self.write_reg_async(reg::TPG_EN_DUOUT, 0x00).await?;

        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = exp;
        self.gain_0p3db = 0;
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
        self.enter_standby_async().await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;
        self.write_table_async(table).await?;
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_0p3db = 0;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE, 0x00).await?;
        self.write_reg_async(reg::XMSTA, 0x00).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.enter_standby_async().await
    }

    /// Async twin of [`set_vmax`](Self::set_vmax).
    pub async fn set_vmax_async(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        let max_exp = clamped.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        let new_exp = self.exposure_lines.min(max_exp);
        let shr0 = exposure_lines_to_shr0(clamped, new_exp);

        self.write_reg_async(reg::REGHOLD, 0x01).await?;
        self.write_u20_le_async(reg::VMAX_LO, u32::from(clamped))
            .await?;
        self.write_u20_le_async(reg::SHR0_LO, u32::from(shr0))
            .await?;
        self.write_reg_async(reg::REGHOLD, 0x00).await?;

        self.vmax = clamped;
        self.exposure_lines = new_exp;
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target = self
            .mode
            .vmax_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vmax_async(target).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shr0 = exposure_lines_to_shr0(self.vmax, clamped);
        self.write_u20_le_async(reg::SHR0_LO, u32::from(shr0))
            .await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_0p3db`](Self::set_gain_0p3db).
    pub async fn set_gain_0p3db_async(&mut self, code: u8) -> Result<u8> {
        let clamped = code.min(GAIN_MAX_0P3DB);
        self.write_u16_le_async(reg::GAIN_PCG_0_LO, u16::from(clamped))
            .await?;
        self.gain_0p3db = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let applied = self.set_gain_0p3db_async(gain_q8_to_0p3db(gain_q8)).await?;
        Ok(u16::from(applied))
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_0p3db: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let shr0 = exposure_lines_to_shr0(self.vmax, exp);
        let gain = gain_0p3db.min(GAIN_MAX_0P3DB);

        self.write_reg_async(reg::REGHOLD, 0x01).await?;
        self.write_u20_le_async(reg::SHR0_LO, u32::from(shr0))
            .await?;
        self.write_u16_le_async(reg::GAIN_PCG_0_LO, u16::from(gain))
            .await?;
        self.write_reg_async(reg::REGHOLD, 0x00).await?;

        self.exposure_lines = exp;
        self.gain_0p3db = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(flip, self.vflip).await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(self.hflip, flip).await
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let prev_h = self.hflip;
        let prev_v = self.vflip;
        self.hflip = hflip;
        self.vflip = vflip;
        if let Err(e) = self
            .write_reg_async(reg::REVERSE, self.reverse_byte())
            .await
        {
            self.hflip = prev_h;
            self.vflip = prev_v;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        match pattern.mode_code() {
            None => {
                self.write_reg_async(reg::TPG_EN_DUOUT, 0x00).await?;
            }
            Some(code) => {
                self.write_reg_async(reg::TPG_PATSEL_DUOUT, code).await?;
                self.write_reg_async(reg::TPG_COLORWIDTH, 0x11).await?;
                self.write_reg_async(reg::TPG_EN_DUOUT, 0x01).await?;
            }
        }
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

    async fn write_u16_le_async(&mut self, lo_register: u16, value: u16) -> Result<()> {
        let [b0, b1] = value.to_le_bytes();
        self.write_reg_async(lo_register, b0).await?;
        self.write_reg_async(lo_register + 1, b1).await
    }

    async fn write_u20_le_async(&mut self, lo_register: u16, value: u32) -> Result<()> {
        let masked = value & 0x000F_FFFF;
        self.write_reg_async(lo_register, (masked & 0xFF) as u8)
            .await?;
        self.write_reg_async(lo_register + 1, ((masked >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(lo_register + 2, ((masked >> 16) & 0x0F) as u8)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx415<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx415::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx415::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx415::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx415::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx415::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx415::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx415::set_vflip_async(self, flip).await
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
    fn mode_timings_shr0_and_0p3db_gains_are_exact() {
        let uhd30 = Mode::Uhd3864x2192Fps30.info();
        assert_eq!(uhd30.default_fps_x10(), 300); // 74.25e6 / (1100 * 2250) = 30.000 fps
        assert_eq!(uhd30.vmax_for_fps_x10(0), None);
        // 135 lines * 1100 / 74.25 MHz = 2000 us EXACT.
        assert_eq!(uhd30.lines_to_exposure_us(135), 2_000);
        assert_eq!(uhd30.exposure_us_to_lines(2_000), 135);

        let uhd60 = Mode::Uhd3864x2192Fps60.info();
        assert_eq!(uhd60.default_fps_x10(), 600);
        assert_eq!(uhd60.lines_to_exposure_us(135), 1_000);
        assert_eq!(uhd60.exposure_us_to_lines(1_000), 135);
        assert!(Mode::Uhd3864x2192Fps60.requires_four_lanes());

        let hd60 = Mode::Hd1920x1080Fps60.info();
        assert_eq!(hd60.default_fps_x10(), 600);
        assert_eq!(hd60.vmax_for_fps_x10(300), Some(2_250));

        // SHR0 = VMAX - exposure_lines, clamped >= SHR0_MIN (8).
        assert_eq!(exposure_lines_to_shr0(2_250, 1_000), 1_250);
        assert_eq!(exposure_lines_to_shr0(2_250, 2_250), SHR0_MIN);
        assert_eq!(exposure_lines_to_shr0(2_250, 0), 2_246);

        // 0.3 dB gain steps (0..=240 = 0.0..=72.0 dB).
        assert_eq!(gain_q8_to_0p3db(256), 0);
        assert_eq!(gain_q8_to_0p3db(512), 20);
        assert_eq!(gain_q8_to_0p3db(1_024), 40);
        assert_eq!(gain_q8_to_0p3db(u16::MAX), 161);
        assert_eq!(gain_reg_to_db_x10(240), 720);
    }
}
