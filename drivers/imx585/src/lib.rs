//! Generic, board-agnostic Sony IMX585 STARVIS 2 8.4 MP 1/1.2" 4K (`3840x2160`) 4-lane / 2-lane
//! MIPI-CSI CMOS image sensor driver over I2C (`0x1A` default or `0x37` alternate address,
//! 16-bit big-endian register addresses with little-endian multi-byte register fields).
//!
//! Status: `untested on board`.
//!
//! Supports `Uhd3840x2160Fps30`, `Uhd3840x2160Fps60`, and `Fhd1920x1080Fps60` operating modes
//! across 4-lane/2-lane MIPI-CSI and 10-bit/12-bit RAW profiles, pure-32-bit `VMAX`/`SHR0`
//! exposure & frame-rate control, `0.0..=72.0 dB` gain in `0.3 dB` steps (`0..=240`) with
//! STARVIS 2 Low/High Conversion Gain (`LCG`/`HCG`, `FDG_SEL0`), atomic `REGHOLD` grouped
//! updates, separate `HREVERSE`/`VREVERSE` flips, built-in test pattern generator (`TPG`), and
//! caller-supplied board register tables via [`Imx585::init_with_table`]. Operates purely in
//! `#![no_std]` with zero floating-point codegen, zero `__udivdi3`, and zero steady-state heap
//! allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x3000..=0x3002`, `0x3018`, `0x3020..=0x3023`, `0x3028..=0x302D`,
//! `0x3030`, `0x3040`, `0x3050..=0x3052`, `0x3070..=0x3071`, `0x30DC..=0x30DD`, `0x30E0`,
//! `0x30E2`), I2C addresses (`0x1A`/`0x37`), `SHR0 = VMAX - exposure` shutter inversion
//! (`SHR0 >= 3`), `0.3 dB` gain (`0..=240`), and `FDG_SEL0` conversion gain are transcribed from
//! the Sony IMX585-AAQJ1 datasheet and open-source Linux STARVIS 2 drivers.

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

/// Default 7-bit I2C address of the Sony IMX585 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;
/// Alternate 7-bit I2C address of the Sony IMX585 selected via address strap (`0x37`).
pub const ALT_ADDRESS: u8 = 0x37;

/// Full active 4K pixel array width (`3840`).
pub const ARRAY_WIDTH: u16 = 3_840;
/// Full active 4K pixel array height (`2160`).
pub const ARRAY_HEIGHT: u16 = 2_160;

/// Standard 4K30 / 1080p60 pixel rate in Hz (`148.5 MHz = 32 * 15_625 * 297`).
pub const PIXEL_RATE_30FPS_HZ: u32 = 148_500_000;
/// High-rate 4K60 pixel rate in Hz (`297.0 MHz = 64 * 15_625 * 297`).
pub const PIXEL_RATE_60FPS_HZ: u32 = 297_000_000;

/// Maximum 16-bit `VMAX` supported by integer timing helpers (20-bit hardware max `0xFFFFF`).
pub const VMAX_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Minimum `SHR0` shutter offset in lines (`3` per IMX585 datasheet, so `exposure <= VMAX - 3`).
pub const SHR0_MIN: u16 = 3;

/// Maximum gain register code (`240` = `72.0 dB` in `0.3 dB` steps).
pub const GAIN_MAX_0P3DB: u8 = 240;
/// Default auto-HCG switchover threshold (`34` = `10.2 dB`).
pub const DEFAULT_HCG_THRESHOLD_0P3DB: u8 = 34;

/// Standby-exit settle delay in milliseconds.
const STANDBY_WAIT_MS: u32 = 5;

/// One octave (`0..=19` steps of `0.3 dB` = `0.0..=5.7 dB`) in Q8.8 (`256 * 10^(k * 0.3 / 20)`).
const OCTAVE_Q8_TABLE: [u16; 20] = [
    256, 265, 274, 284, 294, 304, 315, 326, 338, 350, 362, 375, 388, 402, 416, 430, 445, 461, 477,
    494,
];

/// Sony IMX585 STARVIS 2 16-bit register map (multi-byte fields are LITTLE-ENDIAN).
pub mod reg {
    /// Standby control (`0x00` operating, `0x01` standby).
    pub const STANDBY: u16 = 0x3000;
    /// Register hold (`0x01` hold, `0x00` release/apply on next frame).
    pub const REGHOLD: u16 = 0x3001;
    /// Master mode start/stop (`0x00` master active, `0x01` master stop).
    pub const XMSTA: u16 = 0x3002;
    /// Window / binning readout mode (`0x00` All-pixel 4K, `0x02` 2x2-binned 1080p).
    pub const WINMODE: u16 = 0x3018;
    /// Horizontal mirror (`0x00` normal, `0x01` inverted).
    pub const HREVERSE: u16 = 0x3020;
    /// Vertical flip (`0x00` normal, `0x01` inverted).
    pub const VREVERSE: u16 = 0x3021;
    /// ADC bit depth (`0x00` 10-bit, `0x01` 12-bit).
    pub const ADBIT: u16 = 0x3022;
    /// CSI output bit depth (`0x00` 10-bit, `0x01` 12-bit).
    pub const MDBIT: u16 = 0x3023;
    /// Vertical frame length (`VMAX`) 20-bit LE (`0x3028..=0x302A`).
    pub const VMAX_LO: u16 = 0x3028;
    /// Horizontal line length (`HMAX`) 16-bit LE (`0x302C..=0x302D`).
    pub const HMAX_LO: u16 = 0x302C;
    /// Conversion gain select (`0x00` LCG, `0x01` HCG).
    pub const FDG_SEL0: u16 = 0x3030;
    /// MIPI CSI-2 lane mode (`0x01` = 2 lanes, `0x03` = 4 lanes).
    pub const LANEMODE: u16 = 0x3040;
    /// Shutter offset (`SHR0 = VMAX - exposure`) 20-bit LE (`0x3050..=0x3052`).
    pub const SHR0_LO: u16 = 0x3050;
    /// Gain register 16-bit LE (`0..=240` = `0.0..=72.0 dB` in `0.3 dB` steps).
    pub const GAIN_0_LO: u16 = 0x3070;
    /// Black level offset 16-bit LE (`0x0032` = 50 for 10-bit, `0x00C8` = 200 for 12-bit).
    pub const BLKLEVEL_LO: u16 = 0x30DC;
    /// Test pattern generator enable (`0x00` off, `0x01` on).
    pub const TPG_EN_DUOUT: u16 = 0x30E0;
    /// Test pattern selection (`0x00` all-0, `0x01` solid, `0x0A` color bars, `0x0B` horizontal).
    pub const TPG_PATSEL_DUOUT: u16 = 0x30E2;

    /// `STANDBY` bit 0 (`1` = standby, `0` = streaming).
    pub const STANDBY_BIT: u8 = 0x01;
    /// `WINMODE` all-pixel 4K (`3840x2160`) readout.
    pub const WINMODE_ALL_PIXEL: u8 = 0x00;
    /// `WINMODE` 2x2-binned 1080p (`1920x1080`) readout.
    pub const WINMODE_BIN2X2_1080P: u8 = 0x02;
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

/// MIPI-CSI data lane profile (`reg::LANEMODE`, `0x3040`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneConfig {
    /// 2-lane MIPI-CSI (`0x01`).
    TwoLane,
    /// 4-lane MIPI-CSI (`0x03`, default for 4K throughput).
    #[default]
    FourLane,
}

impl LaneConfig {
    const fn reg_code(self) -> u8 {
        match self {
            Self::TwoLane => 0x01,
            Self::FourLane => 0x03,
        }
    }
}

/// ADC / CSI output bit depth (`ADBIT` / `MDBIT` / `BLKLEVEL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitDepth {
    /// 10-bit RAW10 (`ADBIT = 0x00`, `MDBIT = 0x00`, `BLKLEVEL = 50`).
    #[default]
    Raw10,
    /// 12-bit RAW12 (`ADBIT = 0x01`, `MDBIT = 0x01`, `BLKLEVEL = 200`).
    Raw12,
}

impl BitDepth {
    const fn reg_bit(self) -> u8 {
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

/// STARVIS 2 conversion gain selection (`reg::FDG_SEL0`, `0x3030`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversionGain {
    /// Force Low Conversion Gain (maximum full-well capacity).
    Lcg,
    /// Force High Conversion Gain (lowest read noise in ultra-low light).
    Hcg,
    /// Automatically engage HCG when gain code `>= threshold_0p3db` (`0.3 dB` units).
    AutoHcg {
        /// Gain threshold in `0.3 dB` steps (default `34` = `10.2 dB`).
        threshold_0p3db: u8,
    },
}

impl Default for ConversionGain {
    fn default() -> Self {
        Self::AutoHcg {
            threshold_0p3db: DEFAULT_HCG_THRESHOLD_0P3DB,
        }
    }
}

/// Built-in IMX585 test pattern generator modes (`TPG_EN_DUOUT` / `TPG_PATSEL_DUOUT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout.
    #[default]
    Disabled,
    /// Solid all-zero black frame (`0x00`).
    AllZero,
    /// Solid constant mid-level frame (`0x01`).
    SolidColor,
    /// Vertical 8-bar color bars (`0x0A`).
    ColorBars,
    /// Horizontal color bars (`0x0B`).
    HorizontalBars,
}

impl TestPattern {
    const fn regs(self) -> (u8, u8) {
        match self {
            Self::Disabled => (0x00, 0x00),
            Self::AllZero => (0x01, 0x00),
            Self::SolidColor => (0x01, 0x01),
            Self::ColorBars => (0x01, 0x0A),
            Self::HorizontalBars => (0x01, 0x0B),
        }
    }
}

/// Built-in Sony IMX585 STARVIS 2 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 4K UHD `3840x2160` @ 30.0 FPS (`148.5 MHz`, `HMAX = 2200`, `VMAX = 2250`).
    #[default]
    Uhd3840x2160Fps30,
    /// Full 4K UHD `3840x2160` @ 60.0 FPS (`297.0 MHz`, `HMAX = 2200`, `VMAX = 2250`).
    Uhd3840x2160Fps60,
    /// 2x2-binned 1080p `1920x1080` @ 60.0 FPS (`148.5 MHz`, `HMAX = 2200`, `VMAX = 1125`).
    Fhd1920x1080Fps60,
}

impl Mode {
    /// Returns the mode's timing and window metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Uhd3840x2160Fps30 => ModeInfo {
                width: 3_840,
                height: 2_160,
                hmax: 2_200,
                default_vmax: 2_250,
                min_vmax: 2_250,
                pixel_rate_hz: PIXEL_RATE_30FPS_HZ,
                winmode: reg::WINMODE_ALL_PIXEL,
            },
            Self::Uhd3840x2160Fps60 => ModeInfo {
                width: 3_840,
                height: 2_160,
                hmax: 2_200,
                default_vmax: 2_250,
                min_vmax: 2_250,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
                winmode: reg::WINMODE_ALL_PIXEL,
            },
            Self::Fhd1920x1080Fps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hmax: 2_200,
                default_vmax: 1_125,
                min_vmax: 1_125,
                pixel_rate_hz: PIXEL_RATE_30FPS_HZ,
                winmode: reg::WINMODE_BIN2X2_1080P,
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
    /// Horizontal line length (`HMAX`) in pixel clocks.
    pub hmax: u16,
    /// Default vertical frame length (`VMAX`) in lines.
    pub default_vmax: u16,
    /// Minimum safe `VMAX` in lines.
    pub min_vmax: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// `WINMODE` (`0x3018`) register byte.
    pub winmode: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, VMAX_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.hmax == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
        let denom = (self.hmax as u64) * 1_000_000u64;
        let lines = div_u64_by_u16(
            div_u64_by_1_000_000(num.saturating_add(denom / 2)),
            self.hmax,
        );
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
        let num = (lines as u64) * (self.hmax as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_30FPS_HZ {
            // 148_500_000 = 32 * 15_625 * 297
            div_u64_by_u16(div_u64_by_u16(rounded >> 5, 15_625), 297)
        } else if self.pixel_rate_hz == PIXEL_RATE_60FPS_HZ {
            // 297_000_000 = 64 * 15_625 * 297
            div_u64_by_u16(div_u64_by_u16(rounded >> 6, 15_625), 297)
        } else {
            div_u64_fallback(rounded, rate)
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

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into Sony `0.3 dB`
/// register steps (`0..=240`) using pure 32-bit integer arithmetic (zero floats).
pub const fn gain_q8_to_0p3db(gain_q8: u16) -> u8 {
    if gain_q8 <= 256 {
        return 0;
    }
    let target = gain_q8 as u32;
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while oct < 7 && (base << 1) <= target {
        oct += 1;
        base <<= 1;
    }
    let norm = (target + (1u32 << oct >> 1)) >> oct;
    let mut best_idx: u32 = 0;
    let mut best_diff: u32 = u32::MAX;
    let mut idx: u32 = 0;
    while idx < 20 {
        let entry = OCTAVE_Q8_TABLE[idx as usize] as u32;
        let diff = norm.abs_diff(entry);
        if diff < best_diff {
            best_diff = diff;
            best_idx = idx;
        }
        idx += 1;
    }
    if norm.abs_diff(512) < best_diff {
        let steps = (oct + 1) * 20;
        if steps > GAIN_MAX_0P3DB as u32 {
            GAIN_MAX_0P3DB
        } else {
            steps as u8
        }
    } else {
        let steps = oct * 20 + best_idx;
        if steps > GAIN_MAX_0P3DB as u32 {
            GAIN_MAX_0P3DB
        } else {
            steps as u8
        }
    }
}

/// Converts a Sony `0.3 dB` gain register code (`0..=240`) back into Q8.8 linear gain,
/// saturating at `u16::MAX`.
pub const fn gain_0p3db_to_q8(steps: u8) -> u16 {
    let clamped = if steps > GAIN_MAX_0P3DB {
        GAIN_MAX_0P3DB
    } else {
        steps
    };
    let oct = (clamped / 20) as u32;
    let rem = (clamped % 20) as usize;
    let base = OCTAVE_Q8_TABLE[rem] as u32;
    if oct >= 8 {
        return u16::MAX;
    }
    let val = base << oct;
    if val > u16::MAX as u32 {
        u16::MAX
    } else {
        val as u16
    }
}

/// Static sensor hardware configuration for [`Imx585::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default, `0x37` alternate).
    pub address: u8,
    /// MIPI-CSI lane count (`FourLane` default or `TwoLane`).
    pub lanes: LaneConfig,
    /// ADC / CSI output bit depth (`Raw10` or `Raw12`).
    pub bit_depth: BitDepth,
    /// STARVIS 2 conversion gain policy (`Lcg`, `Hcg`, or `AutoHcg`).
    pub conversion_gain: ConversionGain,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            lanes: LaneConfig::FourLane,
            bit_depth: BitDepth::Raw10,
            conversion_gain: ConversionGain::AutoHcg {
                threshold_0p3db: DEFAULT_HCG_THRESHOLD_0P3DB,
            },
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and 4-lane RAW10 AutoHCG defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: LaneConfig::FourLane,
            bit_depth: BitDepth::Raw10,
            conversion_gain: ConversionGain::AutoHcg {
                threshold_0p3db: DEFAULT_HCG_THRESHOLD_0P3DB,
            },
            hflip: false,
            vflip: false,
        }
    }

    /// Sets MIPI lane count and RAW bit depth.
    pub const fn with_link(mut self, lanes: LaneConfig, bit_depth: BitDepth) -> Self {
        self.lanes = lanes;
        self.bit_depth = bit_depth;
        self
    }

    /// Sets STARVIS 2 conversion gain policy (`Lcg`, `Hcg`, or `AutoHcg`).
    pub const fn with_conversion_gain(mut self, conversion_gain: ConversionGain) -> Self {
        self.conversion_gain = conversion_gain;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic Sony IMX585 STARVIS 2 8.4 MP 1/1.2" 4K MIPI-CSI camera sensor driver.
#[derive(Debug)]
pub struct Imx585<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    vmax: u16,
    exposure_lines: u16,
    gain_0p3db: u8,
    hcg_active: bool,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Imx585<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Uhd3840x2160Fps30.info();
        let hcg_active = matches!(config.conversion_gain, ConversionGain::Hcg);
        Ok(Self {
            bus,
            config,
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - SHR0_MIN,
            gain_0p3db: 0,
            hcg_active,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1A`, 4-lane RAW10 AutoHCG defaults).
    pub const fn with_default_address(bus: I) -> Self {
        Self::with_fixed_address(bus, DEFAULT_ADDRESS)
    }

    /// Creates a driver at [`ALT_ADDRESS`] (`0x37`, 4-lane RAW10 AutoHCG defaults).
    pub const fn with_alt_address(bus: I) -> Self {
        Self::with_fixed_address(bus, ALT_ADDRESS)
    }

    const fn with_fixed_address(bus: I, address: u8) -> Self {
        let mode = Mode::Uhd3840x2160Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address,
                lanes: LaneConfig::FourLane,
                bit_depth: BitDepth::Raw10,
                conversion_gain: ConversionGain::AutoHcg {
                    threshold_0p3db: DEFAULT_HCG_THRESHOLD_0P3DB,
                },
                hflip: false,
                vflip: false,
            },
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - SHR0_MIN,
            gain_0p3db: 0,
            hcg_active: false,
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

    /// Returns the configured [`LaneConfig`].
    pub const fn lanes(&self) -> LaneConfig {
        self.config.lanes
    }

    /// Returns the configured [`BitDepth`].
    pub const fn bit_depth(&self) -> BitDepth {
        self.config.bit_depth
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current vertical frame length (`VMAX`).
    pub const fn vmax(&self) -> u16 {
        self.vmax
    }

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the corresponding STARVIS 2 `SHR0` shutter offset (`VMAX - exposure_lines`).
    pub const fn shr0(&self) -> u32 {
        (self.vmax as u32).saturating_sub(self.exposure_lines as u32)
    }

    /// Returns the current gain register code in `0.3 dB` steps (`0..=240`).
    pub const fn gain_0p3db(&self) -> u8 {
        self.gain_0p3db
    }

    /// Returns whether High Conversion Gain (`HCG`) is currently active.
    pub const fn is_hcg_active(&self) -> bool {
        self.hcg_active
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
        let max = self.vmax.saturating_sub(SHR0_MIN).max(EXPOSURE_MIN);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn resolve_hcg(&self, gain_0p3db: u8) -> bool {
        match self.config.conversion_gain {
            ConversionGain::Lcg => false,
            ConversionGain::Hcg => true,
            ConversionGain::AutoHcg { threshold_0p3db } => gain_0p3db >= threshold_0p3db,
        }
    }
}

impl<I: I2c> Imx585<I> {
    /// Non-destructively verifies IMX585 register presence (`STANDBY <= 1` and `ADBIT <= 1`).
    pub fn probe(&mut self) -> Result<()> {
        let standby = self.read_reg(reg::STANDBY)?;
        let adbit = self.read_reg(reg::ADBIT)?;
        if standby > 0x01 || adbit > 0x01 {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Probes, places sensor in standby, programs lanes, bit depth, black level, window mode,
    /// `HMAX`/`VMAX`, default `SHR0`, unity gain / HCG, flips, and leaves sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::STANDBY, reg::STANDBY_BIT)?;
        self.write_reg(reg::XMSTA, 0x01)?;
        delay.delay_ms(STANDBY_WAIT_MS);

        let info = mode.info();
        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = self.clamped_exposure(info.default_vmax - SHR0_MIN);
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg(reg::WINMODE, info.winmode)?;
        self.write_reg(reg::ADBIT, self.config.bit_depth.reg_bit())?;
        self.write_reg(reg::MDBIT, self.config.bit_depth.reg_bit())?;
        self.write_u16_le(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())?;
        self.write_reg(reg::LANEMODE, self.config.lanes.reg_code())?;
        self.write_u16_le(reg::HMAX_LO, info.hmax)?;
        self.write_u20_le(reg::VMAX_LO, u32::from(self.vmax))?;
        self.write_u20_le(reg::SHR0_LO, self.shr0())?;
        self.write_reg(reg::FDG_SEL0, u8::from(self.hcg_active))?;
        self.write_u16_le(reg::GAIN_0_LO, u16::from(self.gain_0p3db))?;
        self.write_reg(reg::HREVERSE, u8::from(self.hflip))?;
        self.write_reg(reg::VREVERSE, u8::from(self.vflip))?;
        self.write_reg(reg::TPG_EN_DUOUT, 0x00)?;
        self.write_reg(reg::TPG_PATSEL_DUOUT, 0x00)?;
        Ok(())
    }

    /// Probes, enters standby, replays a caller-supplied register table verbatim, applies `mode`
    /// metadata & flips, and leaves the sensor in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::STANDBY, reg::STANDBY_BIT)?;
        self.write_reg(reg::XMSTA, 0x01)?;
        delay.delay_ms(STANDBY_WAIT_MS);
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(SHR0_MIN));
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.streaming = false;
        self.write_reg(reg::HREVERSE, u8::from(self.hflip))?;
        self.write_reg(reg::VREVERSE, u8::from(self.vflip))?;
        self.write_reg(reg::STANDBY, reg::STANDBY_BIT)?;
        Ok(())
    }

    /// Exits standby and starts master-mode MIPI-CSI streaming (`STANDBY = 0`, `XMSTA = 0`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::STANDBY, 0x00)?;
        self.write_reg(reg::XMSTA, 0x00)?;
        self.streaming = true;
        Ok(())
    }

    /// Halts master mode and enters standby (`XMSTA = 1`, `STANDBY = 1`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::XMSTA, 0x01)?;
        self.write_reg(reg::STANDBY, reg::STANDBY_BIT)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets `VMAX`, clamped to `[mode.min_vmax, VMAX_MAX]`, atomically re-writing `SHR0` via
    /// `REGHOLD` to preserve effective exposure lines.
    pub fn set_vmax(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        let prev_vmax = self.vmax;
        let prev_exp = self.exposure_lines;
        self.vmax = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let shr0 = self.shr0();
        let res = self
            .write_reg(reg::REGHOLD, 0x01)
            .and_then(|()| self.write_u20_le(reg::VMAX_LO, u32::from(clamped)))
            .and_then(|()| self.write_u20_le(reg::SHR0_LO, shr0))
            .and_then(|()| self.write_reg(reg::REGHOLD, 0x00));
        if res.is_err() {
            self.vmax = prev_vmax;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Adjusts `VMAX` for target `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vmax = self
            .mode
            .vmax_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vmax(target_vmax)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets exposure in whole lines (`SHR0 = VMAX - lines`, with `SHR0 >= SHR0_MIN`).
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shr0 = u32::from(self.vmax).saturating_sub(u32::from(clamped));
        self.write_u20_le(reg::SHR0_LO, shr0)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets gain in `0.3 dB` steps (`0..=240`) and updates `FDG_SEL0` (`HCG`) per [`ConversionGain`].
    pub fn set_gain_0p3db(&mut self, steps: u8) -> Result<u8> {
        let clamped = steps.min(GAIN_MAX_0P3DB);
        let next_hcg = self.resolve_hcg(clamped);
        if next_hcg != self.hcg_active {
            self.write_reg(reg::REGHOLD, 0x01)?;
            self.write_reg(reg::FDG_SEL0, u8::from(next_hcg))?;
            self.write_u16_le(reg::GAIN_0_LO, u16::from(clamped))?;
            self.write_reg(reg::REGHOLD, 0x00)?;
            self.hcg_active = next_hcg;
        } else {
            self.write_u16_le(reg::GAIN_0_LO, u16::from(clamped))?;
        }
        self.gain_0p3db = clamped;
        Ok(clamped)
    }

    /// Sets gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let steps = gain_q8_to_0p3db(gain_q8);
        self.set_gain_0p3db(steps)?;
        Ok(gain_0p3db_to_q8(steps))
    }

    /// Updates [`ConversionGain`] policy and immediately writes `FDG_SEL0`.
    pub fn set_conversion_gain(&mut self, policy: ConversionGain) -> Result<bool> {
        let prev_policy = self.config.conversion_gain;
        self.config.conversion_gain = policy;
        let next_hcg = self.resolve_hcg(self.gain_0p3db);
        if let Err(e) = self.write_reg(reg::FDG_SEL0, u8::from(next_hcg)) {
            self.config.conversion_gain = prev_policy;
            return Err(e);
        }
        self.hcg_active = next_hcg;
        Ok(next_hcg)
    }

    /// Atomically updates `SHR0`, `GAIN_0`, and `FDG_SEL0` via `REGHOLD` (`0x3001`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_0p3db: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_0p3db.min(GAIN_MAX_0P3DB);
        let shr0 = u32::from(self.vmax).saturating_sub(u32::from(exp));
        let next_hcg = self.resolve_hcg(gain);
        self.write_reg(reg::REGHOLD, 0x01)?;
        self.write_u20_le(reg::SHR0_LO, shr0)?;
        self.write_reg(reg::FDG_SEL0, u8::from(next_hcg))?;
        self.write_u16_le(reg::GAIN_0_LO, u16::from(gain))?;
        self.write_reg(reg::REGHOLD, 0x00)?;
        self.exposure_lines = exp;
        self.gain_0p3db = gain;
        self.hcg_active = next_hcg;
        Ok((exp, gain))
    }

    /// Enables or disables horizontal mirror (`HREVERSE`, `0x3020`) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg(reg::HREVERSE, u8::from(flip));
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`VREVERSE`, `0x3021`) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::VREVERSE, u8::from(flip));
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in test pattern generator (`TPG_EN_DUOUT` / `TPG_PATSEL_DUOUT`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        let (en, sel) = pattern.regs();
        self.write_reg(reg::TPG_PATSEL_DUOUT, sel)?;
        self.write_reg(reg::TPG_EN_DUOUT, en)?;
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

    fn write_u16_le(&mut self, lo_reg: u16, value: u16) -> Result<()> {
        let [lo, hi] = value.to_le_bytes();
        self.write_reg(lo_reg, lo)?;
        self.write_reg(lo_reg + 1, hi)
    }

    fn write_u20_le(&mut self, lo_reg: u16, value: u32) -> Result<()> {
        let masked = value & 0x000F_FFFF;
        self.write_reg(lo_reg, (masked & 0xFF) as u8)?;
        self.write_reg(lo_reg + 1, ((masked >> 8) & 0xFF) as u8)?;
        self.write_reg(lo_reg + 2, ((masked >> 16) & 0x0F) as u8)
    }
}

impl<I: I2c> CameraControl for Imx585<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx585::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx585::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx585::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx585::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx585::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx585::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx585::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx585<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        let standby = self.read_reg_async(reg::STANDBY).await?;
        let adbit = self.read_reg_async(reg::ADBIT).await?;
        if standby > 0x01 || adbit > 0x01 {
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
        self.write_reg_async(reg::STANDBY, reg::STANDBY_BIT).await?;
        self.write_reg_async(reg::XMSTA, 0x01).await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;

        let info = mode.info();
        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = self.clamped_exposure(info.default_vmax - SHR0_MIN);
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg_async(reg::WINMODE, info.winmode).await?;
        self.write_reg_async(reg::ADBIT, self.config.bit_depth.reg_bit())
            .await?;
        self.write_reg_async(reg::MDBIT, self.config.bit_depth.reg_bit())
            .await?;
        self.write_u16_le_async(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())
            .await?;
        self.write_reg_async(reg::LANEMODE, self.config.lanes.reg_code())
            .await?;
        self.write_u16_le_async(reg::HMAX_LO, info.hmax).await?;
        self.write_u20_le_async(reg::VMAX_LO, u32::from(self.vmax))
            .await?;
        self.write_u20_le_async(reg::SHR0_LO, self.shr0()).await?;
        self.write_reg_async(reg::FDG_SEL0, u8::from(self.hcg_active))
            .await?;
        self.write_u16_le_async(reg::GAIN_0_LO, u16::from(self.gain_0p3db))
            .await?;
        self.write_reg_async(reg::HREVERSE, u8::from(self.hflip))
            .await?;
        self.write_reg_async(reg::VREVERSE, u8::from(self.vflip))
            .await?;
        self.write_reg_async(reg::TPG_EN_DUOUT, 0x00).await?;
        self.write_reg_async(reg::TPG_PATSEL_DUOUT, 0x00).await?;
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
        self.write_reg_async(reg::STANDBY, reg::STANDBY_BIT).await?;
        self.write_reg_async(reg::XMSTA, 0x01).await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(SHR0_MIN));
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.streaming = false;
        self.write_reg_async(reg::HREVERSE, u8::from(self.hflip))
            .await?;
        self.write_reg_async(reg::VREVERSE, u8::from(self.vflip))
            .await?;
        self.write_reg_async(reg::STANDBY, reg::STANDBY_BIT).await?;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::STANDBY, 0x00).await?;
        self.write_reg_async(reg::XMSTA, 0x00).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::XMSTA, 0x01).await?;
        self.write_reg_async(reg::STANDBY, reg::STANDBY_BIT).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vmax`](Self::set_vmax).
    pub async fn set_vmax_async(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        let prev_vmax = self.vmax;
        let prev_exp = self.exposure_lines;
        self.vmax = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let shr0 = self.shr0();
        let res = async {
            self.write_reg_async(reg::REGHOLD, 0x01).await?;
            self.write_u20_le_async(reg::VMAX_LO, u32::from(clamped))
                .await?;
            self.write_u20_le_async(reg::SHR0_LO, shr0).await?;
            self.write_reg_async(reg::REGHOLD, 0x00).await
        }
        .await;
        if res.is_err() {
            self.vmax = prev_vmax;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vmax = self
            .mode
            .vmax_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vmax_async(target_vmax).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shr0 = u32::from(self.vmax).saturating_sub(u32::from(clamped));
        self.write_u20_le_async(reg::SHR0_LO, shr0).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_0p3db`](Self::set_gain_0p3db).
    pub async fn set_gain_0p3db_async(&mut self, steps: u8) -> Result<u8> {
        let clamped = steps.min(GAIN_MAX_0P3DB);
        let next_hcg = self.resolve_hcg(clamped);
        if next_hcg != self.hcg_active {
            self.write_reg_async(reg::REGHOLD, 0x01).await?;
            self.write_reg_async(reg::FDG_SEL0, u8::from(next_hcg))
                .await?;
            self.write_u16_le_async(reg::GAIN_0_LO, u16::from(clamped))
                .await?;
            self.write_reg_async(reg::REGHOLD, 0x00).await?;
            self.hcg_active = next_hcg;
        } else {
            self.write_u16_le_async(reg::GAIN_0_LO, u16::from(clamped))
                .await?;
        }
        self.gain_0p3db = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let steps = gain_q8_to_0p3db(gain_q8);
        self.set_gain_0p3db_async(steps).await?;
        Ok(gain_0p3db_to_q8(steps))
    }

    /// Async twin of [`set_conversion_gain`](Self::set_conversion_gain).
    pub async fn set_conversion_gain_async(&mut self, policy: ConversionGain) -> Result<bool> {
        let prev_policy = self.config.conversion_gain;
        self.config.conversion_gain = policy;
        let next_hcg = self.resolve_hcg(self.gain_0p3db);
        if let Err(e) = self
            .write_reg_async(reg::FDG_SEL0, u8::from(next_hcg))
            .await
        {
            self.config.conversion_gain = prev_policy;
            return Err(e);
        }
        self.hcg_active = next_hcg;
        Ok(next_hcg)
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_0p3db: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_0p3db.min(GAIN_MAX_0P3DB);
        let shr0 = u32::from(self.vmax).saturating_sub(u32::from(exp));
        let next_hcg = self.resolve_hcg(gain);
        self.write_reg_async(reg::REGHOLD, 0x01).await?;
        self.write_u20_le_async(reg::SHR0_LO, shr0).await?;
        self.write_reg_async(reg::FDG_SEL0, u8::from(next_hcg))
            .await?;
        self.write_u16_le_async(reg::GAIN_0_LO, u16::from(gain))
            .await?;
        self.write_reg_async(reg::REGHOLD, 0x00).await?;
        self.exposure_lines = exp;
        self.gain_0p3db = gain;
        self.hcg_active = next_hcg;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg_async(reg::HREVERSE, u8::from(flip)).await;
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg_async(reg::VREVERSE, u8::from(flip)).await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        let (en, sel) = pattern.regs();
        self.write_reg_async(reg::TPG_PATSEL_DUOUT, sel).await?;
        self.write_reg_async(reg::TPG_EN_DUOUT, en).await?;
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

    async fn write_u16_le_async(&mut self, lo_reg: u16, value: u16) -> Result<()> {
        let [lo, hi] = value.to_le_bytes();
        self.write_reg_async(lo_reg, lo).await?;
        self.write_reg_async(lo_reg + 1, hi).await
    }

    async fn write_u20_le_async(&mut self, lo_reg: u16, value: u32) -> Result<()> {
        let masked = value & 0x000F_FFFF;
        self.write_reg_async(lo_reg, (masked & 0xFF) as u8).await?;
        self.write_reg_async(lo_reg + 1, ((masked >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(lo_reg + 2, ((masked >> 16) & 0x0F) as u8)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx585<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx585::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx585::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx585::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx585::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx585::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx585::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx585::set_vflip_async(self, flip).await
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
    fn mode_fps_exposure_and_0p3db_gain_are_exact_integer() {
        let uhd30 = Mode::Uhd3840x2160Fps30.info();
        assert_eq!(uhd30.width, ARRAY_WIDTH);
        assert_eq!(uhd30.height, ARRAY_HEIGHT);
        assert_eq!(uhd30.max_fps_x10(), 300);
        assert_eq!(uhd30.vmax_for_fps_x10(150), Some(4_500));
        assert_eq!(uhd30.frame_rate_hz_x10(4_500), 150);
        assert_eq!(uhd30.vmax_for_fps_x10(0), None);
        // 270 lines @ 2200 / 148.5 MHz = 4_000 us exact
        assert_eq!(uhd30.lines_to_exposure_us(270), 4_000);
        assert_eq!(uhd30.exposure_us_to_lines(4_000), 270);

        let uhd60 = Mode::Uhd3840x2160Fps60.info();
        assert_eq!(uhd60.max_fps_x10(), 600);
        assert_eq!(uhd60.vmax_for_fps_x10(300), Some(4_500));
        assert_eq!(uhd60.frame_rate_hz_x10(4_500), 300);
        // 540 lines @ 2200 / 297.0 MHz = 4_000 us exact
        assert_eq!(uhd60.lines_to_exposure_us(540), 4_000);
        assert_eq!(uhd60.exposure_us_to_lines(4_000), 540);

        let fhd60 = Mode::Fhd1920x1080Fps60.info();
        assert_eq!(fhd60.max_fps_x10(), 600);
        assert_eq!(fhd60.vmax_for_fps_x10(300), Some(2_250));
        assert_eq!(fhd60.frame_rate_hz_x10(2_250), 300);
        // 270 lines @ 2200 / 148.5 MHz = 4_000 us exact
        assert_eq!(fhd60.lines_to_exposure_us(270), 4_000);
        assert_eq!(fhd60.exposure_us_to_lines(4_000), 270);

        // 0..=240 (0.0..=72.0 dB) gain conversion
        assert_eq!(gain_q8_to_0p3db(0), 0);
        assert_eq!(gain_q8_to_0p3db(256), 0);
        assert_eq!(gain_q8_to_0p3db(512), 20);
        assert_eq!(gain_q8_to_0p3db(1_024), 40);
        assert_eq!(gain_0p3db_to_q8(0), 256);
        assert_eq!(gain_0p3db_to_q8(20), 512);
        assert_eq!(gain_0p3db_to_q8(40), 1_024);
        assert_eq!(gain_0p3db_to_q8(GAIN_MAX_0P3DB), u16::MAX);
    }
}
