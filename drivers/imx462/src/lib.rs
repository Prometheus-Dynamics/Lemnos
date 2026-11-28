//! Generic, board-agnostic Sony IMX462 STARVIS ultra-low-light 2 MP (`1920x1080`) 2-lane / 4-lane
//! MIPI-CSI CMOS image sensor driver over I2C (`0x1A`, 16-bit big-endian register addresses with
//! little-endian multi-byte register fields).
//!
//! Status: `untested on board`.
//!
//! Supports `Fhd1920x1080Fps60`, `Fhd1920x1080Fps30`, `Hd1280x720Fps60`, and `Hd1280x720Fps120`
//! operating modes across 2-lane/4-lane MIPI-CSI and 10-bit/12-bit RAW profiles, pure-32-bit
//! `VMAX`/`SHS1` exposure & frame-rate control, `0.0..=72.0 dB` gain in `0.3 dB` steps
//! (`0..=240`) with Low/High Conversion Gain (`LCG`/`HCG`) switching, atomic `REGHOLD` grouped
//! updates, horizontal/vertical flips (`CTRL07`), built-in pattern generator (`PGCTRL`), and
//! caller-supplied board register tables via [`Imx462::init_with_table`]. Operates purely in
//! `#![no_std]` with zero floating-point codegen, zero `__udivdi3`, and zero steady-state heap
//! allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x3000..=0x3002`, `0x3005`, `0x3007`, `0x3009..=0x300B`, `0x3014`,
//! `0x3018..=0x301A`, `0x301C..=0x301D`, `0x3020..=0x3022`, `0x308C`, `0x31DC`, `0x3407`,
//! `0x3418`, `0x3441`, `0x3443`, `0x3472`), `148.5 MHz` pixel rate, `SHS1 = VMAX - exposure - 1`
//! shutter inversion, `0.3 dB` gain (`0..=240`), and `HCG` (`FRSEL` bit 4) are transcribed from
//! the Sony IMX462 datasheet and Linux v6.12 `drivers/media/i2c/imx290.c`.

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

/// Default 7-bit I2C address of the Sony IMX462 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;

/// Mask applied to `reg::CHIP_ID` (`0x31DC`) for IMX462 silicon verification.
pub const CHIP_ID_MASK: u8 = 0x07;
/// Expected masked value of `reg::CHIP_ID` (`0x31DC & 0x07 == 0x06`) for IMX462 silicon.
pub const CHIP_ID_EXPECTED: u8 = 0x06;

/// Full active pixel array width (`1920`).
pub const ARRAY_WIDTH: u16 = 1_920;
/// Full active pixel array height (`1080`).
pub const ARRAY_HEIGHT: u16 = 1_080;

/// Nominal pixel clock rate in Hz (`148.5 MHz = 32 * 15_625 * 297`).
pub const PIXEL_RATE_HZ: u32 = 148_500_000;

/// Maximum 16-bit `VMAX` supported by integer timing helpers (18-bit hardware max `0x3FFFF`).
pub const VMAX_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required shutter margin (`SHS1 = VMAX - exposure - 1 >= 1`, so `exposure <= VMAX - 2`).
pub const EXPOSURE_MARGIN: u16 = 2;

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

/// Sony IMX462 16-bit register map (multi-byte fields are LITTLE-ENDIAN).
pub mod reg {
    /// Standby control (`0x00` operating, `0x01` standby).
    pub const STANDBY: u16 = 0x3000;
    /// Register hold (`0x01` hold, `0x00` release/apply on next frame).
    pub const REGHOLD: u16 = 0x3001;
    /// Master mode start/stop (`0x00` master active, `0x01` master stop).
    pub const XMSTA: u16 = 0x3002;
    /// ADC bit depth (`0x00` 10-bit, `0x01` 12-bit).
    pub const ADBIT: u16 = 0x3005;
    /// Window mode (`[6:4]`) and H/V flip (`bit 0` VREVERSE, `bit 1` HREVERSE).
    pub const CTRL07: u16 = 0x3007;
    /// Frame rate select (`[1:0]`) and HCG (`bit 4` `FDG_SEL`).
    pub const FRSEL: u16 = 0x3009;
    /// Black level offset 16-bit LE (`0x003C` = 60 for 10-bit, `0x00F0` = 240 for 12-bit).
    pub const BLKLEVEL_LO: u16 = 0x300A;
    /// Gain in `0.3 dB` steps (`0..=240` = `0.0..=72.0 dB`).
    pub const GAIN: u16 = 0x3014;
    /// Vertical frame length (`VMAX`) 18-bit LE (`0x3018..=0x301A`).
    pub const VMAX_LO: u16 = 0x3018;
    /// Horizontal line length (`HMAX`) 16-bit LE (`0x301C..=0x301D`).
    pub const HMAX_LO: u16 = 0x301C;
    /// Shutter delay (`SHS1 = VMAX - exposure - 1`) 18-bit LE (`0x3020..=0x3022`).
    pub const SHS1_LO: u16 = 0x3020;
    /// Pattern generator control (`0x00` off, `(mode << 4) | 0x03` enabled).
    pub const PGCTRL: u16 = 0x308C;
    /// IMX462 silicon identification register (`bits [2:0] == 0x06`).
    pub const CHIP_ID: u16 = 0x31DC;
    /// MIPI PHY active lane count (`0x01` = 2 lanes, `0x03` = 4 lanes).
    pub const PHY_LANE_NUM: u16 = 0x3407;
    /// CSI output vertical size 16-bit LE (`0x3418..=0x3419`).
    pub const Y_OUT_SIZE_LO: u16 = 0x3418;
    /// CSI data-type format 16-bit LE (`0x0A0A` RAW10, `0x0C0C` RAW12).
    pub const CSI_DT_FMT_LO: u16 = 0x3441;
    /// CSI lane mode (`0x01` = 2 lanes, `0x03` = 4 lanes).
    pub const CSI_LANE_MODE: u16 = 0x3443;
    /// CSI output horizontal size 16-bit LE (`0x3472..=0x3473`).
    pub const X_OUT_SIZE_LO: u16 = 0x3472;

    /// `STANDBY` bit 0 (`1` = standby, `0` = streaming).
    pub const STANDBY_BIT: u8 = 0x01;
    /// `CTRL07` bit 0: vertical reverse (flip).
    pub const CTRL07_VREVERSE: u8 = 0x01;
    /// `CTRL07` bit 1: horizontal reverse (mirror).
    pub const CTRL07_HREVERSE: u8 = 0x02;
    /// `CTRL07` window mode: 1080p full-array (`0x00`).
    pub const CTRL07_WINMODE_1080P: u8 = 0x00;
    /// `CTRL07` window mode: 720p cropped (`0x10`).
    pub const CTRL07_WINMODE_720P: u8 = 0x10;
    /// `FRSEL` bit 4: High Conversion Gain (`FDG_SEL` / `HCG`).
    pub const FRSEL_HCG: u8 = 0x10;
    /// `PGCTRL` enable + pass-through bits (`REGEN | THRU`).
    pub const PGCTRL_ENABLE: u8 = 0x03;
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

/// MIPI-CSI data lane profile (`PHY_LANE_NUM` & `CSI_LANE_MODE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LaneConfig {
    /// 2-lane MIPI-CSI (`0x01`).
    #[default]
    TwoLane,
    /// 4-lane MIPI-CSI (`0x03`).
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

/// ADC / CSI output bit depth (`ADBIT` / `CSI_DT_FMT` / `BLKLEVEL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitDepth {
    /// 10-bit RAW10 (`ADBIT = 0x00`, `CSI_DT_FMT = 0x0A0A`, `BLKLEVEL = 60`).
    #[default]
    Raw10,
    /// 12-bit RAW12 (`ADBIT = 0x01`, `CSI_DT_FMT = 0x0C0C`, `BLKLEVEL = 240`).
    Raw12,
}

impl BitDepth {
    const fn adbit(self) -> u8 {
        match self {
            Self::Raw10 => 0x00,
            Self::Raw12 => 0x01,
        }
    }

    const fn csi_dt_fmt(self) -> u16 {
        match self {
            Self::Raw10 => 0x0A0A,
            Self::Raw12 => 0x0C0C,
        }
    }

    const fn blklevel(self) -> u16 {
        match self {
            Self::Raw10 => 0x003C,
            Self::Raw12 => 0x00F0,
        }
    }
}

/// STARVIS conversion gain selection (`FRSEL.FDG_SEL` bit 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversionGain {
    /// Force Low Conversion Gain (maximum full-well capacity).
    Lcg,
    /// Force High Conversion Gain (lowest read noise in ultra-low light / NIR).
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

/// Built-in IMX462 pattern generator modes (`reg::PGCTRL`, `0x308C`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout (`0x00`).
    #[default]
    Disabled,
    /// Sequence pattern 1 (`0x13`).
    Sequence1,
    /// Horizontal color bars (`0x23`).
    HorizontalBars,
    /// Vertical color bars (`0x33`).
    VerticalBars,
    /// Full 8-bar color bars (`0xA3`).
    ColorBars,
}

impl TestPattern {
    /// Returns the `PGCTRL` (`0x308C`) register byte.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::Sequence1 => (0x01 << 4) | reg::PGCTRL_ENABLE,
            Self::HorizontalBars => (0x02 << 4) | reg::PGCTRL_ENABLE,
            Self::VerticalBars => (0x03 << 4) | reg::PGCTRL_ENABLE,
            Self::ColorBars => (0x0A << 4) | reg::PGCTRL_ENABLE,
        }
    }
}

/// Built-in Sony IMX462 operating modes (`148.5 MHz` pixel clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 1080p `1920x1080` @ 60.0 FPS (`HMAX = 2200`, `VMAX = 1125`).
    #[default]
    Fhd1920x1080Fps60,
    /// Full 1080p `1920x1080` @ 30.0 FPS (`HMAX = 4400`, `VMAX = 1125`).
    Fhd1920x1080Fps30,
    /// Cropped 720p `1280x720` @ 60.0 FPS (`HMAX = 3300`, `VMAX = 750`).
    Hd1280x720Fps60,
    /// Cropped 720p `1280x720` @ 120.0 FPS (`HMAX = 1650`, `VMAX = 750`).
    Hd1280x720Fps120,
}

impl Mode {
    /// Returns the mode's timing and window metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Fhd1920x1080Fps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hmax: 2_200,
                default_vmax: 1_125,
                min_vmax: 1_125,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode_bits: reg::CTRL07_WINMODE_1080P,
                frsel_bits: 0x01,
            },
            Self::Fhd1920x1080Fps30 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hmax: 4_400,
                default_vmax: 1_125,
                min_vmax: 1_125,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode_bits: reg::CTRL07_WINMODE_1080P,
                frsel_bits: 0x02,
            },
            Self::Hd1280x720Fps60 => ModeInfo {
                width: 1_280,
                height: 720,
                hmax: 3_300,
                default_vmax: 750,
                min_vmax: 750,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode_bits: reg::CTRL07_WINMODE_720P,
                frsel_bits: 0x02,
            },
            Self::Hd1280x720Fps120 => ModeInfo {
                width: 1_280,
                height: 720,
                hmax: 1_650,
                default_vmax: 750,
                min_vmax: 750,
                pixel_rate_hz: PIXEL_RATE_HZ,
                winmode_bits: reg::CTRL07_WINMODE_720P,
                frsel_bits: 0x01,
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
    /// `CTRL07` (`0x3007`) window mode bits `[6:4]`.
    pub winmode_bits: u8,
    /// `FRSEL` (`0x3009`) frame-rate selector bits `[1:0]`.
    pub frsel_bits: u8,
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            // 148_500_000 = 32 * 15_625 * 297
            div_u64_by_u16(div_u64_by_u16(rounded >> 5, 15_625), 297)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `600` = `60.0 fps`) for `vmax`.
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
    // Scale target down into [256, 512) matching OCTAVE_Q8_TABLE.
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
    // Also check next octave boundary (512).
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
/// saturating at `u16::MAX` (`~256.0x`).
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

/// Static sensor hardware configuration for [`Imx462::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default).
    pub address: u8,
    /// MIPI-CSI lane count (`TwoLane` or `FourLane`).
    pub lanes: LaneConfig,
    /// ADC / CSI output bit depth (`Raw10` or `Raw12`).
    pub bit_depth: BitDepth,
    /// STARVIS conversion gain policy (`Lcg`, `Hcg`, or `AutoHcg`).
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
            lanes: LaneConfig::TwoLane,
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
    /// Creates a config with custom 7-bit I2C `address` and 2-lane RAW10 AutoHCG defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            lanes: LaneConfig::TwoLane,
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

    /// Sets STARVIS conversion gain policy (`Lcg`, `Hcg`, or `AutoHcg`).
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

/// Generic Sony IMX462 STARVIS ultra-low-light 2 MP MIPI-CSI camera sensor driver.
#[derive(Debug)]
pub struct Imx462<I> {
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

impl<I> Imx462<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Fhd1920x1080Fps60.info();
        let hcg_active = matches!(config.conversion_gain, ConversionGain::Hcg);
        Ok(Self {
            bus,
            config,
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
            gain_0p3db: 0,
            hcg_active,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1A`, 2-lane RAW10 AutoHCG defaults).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Fhd1920x1080Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                lanes: LaneConfig::TwoLane,
                bit_depth: BitDepth::Raw10,
                conversion_gain: ConversionGain::AutoHcg {
                    threshold_0p3db: DEFAULT_HCG_THRESHOLD_0P3DB,
                },
                hflip: false,
                vflip: false,
            },
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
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

    /// Returns the corresponding Sony `SHS1` shutter delay (`VMAX - exposure_lines - 1`).
    pub const fn shs1(&self) -> u32 {
        (self.vmax as u32).saturating_sub(self.exposure_lines as u32 + 1)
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
        let max = self.vmax.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn resolve_hcg(&self, gain_0p3db: u8) -> bool {
        match self.config.conversion_gain {
            ConversionGain::Lcg => false,
            ConversionGain::Hcg => true,
            ConversionGain::AutoHcg { threshold_0p3db } => gain_0p3db >= threshold_0p3db,
        }
    }

    const fn ctrl07_byte(&self) -> u8 {
        let mut v = self.mode.winmode_bits;
        if self.hflip {
            v |= reg::CTRL07_HREVERSE;
        }
        if self.vflip {
            v |= reg::CTRL07_VREVERSE;
        }
        v
    }

    const fn frsel_byte(&self, hcg: bool) -> u8 {
        let mut v = self.mode.frsel_bits;
        if hcg {
            v |= reg::FRSEL_HCG;
        }
        v
    }
}

impl<I: I2c> Imx462<I> {
    /// Reads the raw `CHIP_ID` (`0x31DC`) register byte.
    pub fn chip_id_reg(&mut self) -> Result<u8> {
        self.read_reg(reg::CHIP_ID)
    }

    /// Verifies IMX462 silicon (`CHIP_ID & 0x07 == 0x06`) and confirms `STANDBY` register access.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.chip_id_reg()?;
        if (id & CHIP_ID_MASK) != CHIP_ID_EXPECTED {
            return Err(Status::NO_DEVICE);
        }
        let _ = self.read_reg(reg::STANDBY)?;
        Ok(id)
    }

    /// Probes, places sensor in standby, programs lanes, bit depth, black level, window,
    /// `HMAX`/`VMAX`, default `SHS1`, unity gain / HCG, flips, and leaves sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::STANDBY, reg::STANDBY_BIT)?;
        self.write_reg(reg::XMSTA, 0x01)?;
        delay.delay_ms(STANDBY_WAIT_MS);

        let info = mode.info();
        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = self.clamped_exposure(info.default_vmax - EXPOSURE_MARGIN);
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg(reg::ADBIT, self.config.bit_depth.adbit())?;
        self.write_u16_le(reg::CSI_DT_FMT_LO, self.config.bit_depth.csi_dt_fmt())?;
        self.write_u16_le(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())?;
        self.write_reg(reg::PHY_LANE_NUM, self.config.lanes.reg_code())?;
        self.write_reg(reg::CSI_LANE_MODE, self.config.lanes.reg_code())?;
        self.write_u16_le(reg::X_OUT_SIZE_LO, info.width)?;
        self.write_u16_le(reg::Y_OUT_SIZE_LO, info.height)?;
        self.write_u16_le(reg::HMAX_LO, info.hmax)?;
        self.write_u18_le(reg::VMAX_LO, u32::from(self.vmax))?;
        self.write_u18_le(reg::SHS1_LO, self.shs1())?;
        self.write_reg(reg::CTRL07, self.ctrl07_byte())?;
        self.write_reg(reg::FRSEL, self.frsel_byte(self.hcg_active))?;
        self.write_reg(reg::GAIN, self.gain_0p3db)?;
        self.write_reg(reg::PGCTRL, TestPattern::Disabled.reg_value())?;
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
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.streaming = false;
        self.write_reg(reg::CTRL07, self.ctrl07_byte())?;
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

    /// Sets `VMAX`, clamped to `[mode.min_vmax, VMAX_MAX]`, re-writing `SHS1` to preserve
    /// effective exposure lines.
    pub fn set_vmax(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        let prev_vmax = self.vmax;
        let prev_exp = self.exposure_lines;
        self.vmax = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let shs1 = self.shs1();
        let res = self
            .write_reg(reg::REGHOLD, 0x01)
            .and_then(|()| self.write_u18_le(reg::VMAX_LO, u32::from(clamped)))
            .and_then(|()| self.write_u18_le(reg::SHS1_LO, shs1))
            .and_then(|()| self.write_reg(reg::REGHOLD, 0x00));
        if res.is_err() {
            self.vmax = prev_vmax;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Adjusts `VMAX` for target `fps_x10` (`Hz * 10`, e.g. `600` = `60.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vmax = self
            .mode
            .vmax_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vmax(target_vmax)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets exposure in whole lines (`SHS1 = VMAX - lines - 1`).
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shs1 = u32::from(self.vmax).saturating_sub(u32::from(clamped) + 1);
        self.write_u18_le(reg::SHS1_LO, shs1)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets gain in `0.3 dB` steps (`0..=240`) and updates `HCG` according to [`ConversionGain`].
    pub fn set_gain_0p3db(&mut self, steps: u8) -> Result<u8> {
        let clamped = steps.min(GAIN_MAX_0P3DB);
        let next_hcg = self.resolve_hcg(clamped);
        if next_hcg != self.hcg_active {
            self.write_reg(reg::REGHOLD, 0x01)?;
            self.write_reg(reg::FRSEL, self.frsel_byte(next_hcg))?;
            self.write_reg(reg::GAIN, clamped)?;
            self.write_reg(reg::REGHOLD, 0x00)?;
            self.hcg_active = next_hcg;
        } else {
            self.write_reg(reg::GAIN, clamped)?;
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

    /// Updates [`ConversionGain`] policy and immediately writes `FRSEL` if `HCG` state changes.
    pub fn set_conversion_gain(&mut self, policy: ConversionGain) -> Result<bool> {
        let prev_policy = self.config.conversion_gain;
        self.config.conversion_gain = policy;
        let next_hcg = self.resolve_hcg(self.gain_0p3db);
        if let Err(e) = self.write_reg(reg::FRSEL, self.frsel_byte(next_hcg)) {
            self.config.conversion_gain = prev_policy;
            return Err(e);
        }
        self.hcg_active = next_hcg;
        Ok(next_hcg)
    }

    /// Atomically updates exposure, gain, and HCG using `REGHOLD` (`0x3001`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_0p3db: u8,
    ) -> Result<(u16, u8)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_0p3db.min(GAIN_MAX_0P3DB);
        let shs1 = u32::from(self.vmax).saturating_sub(u32::from(exp) + 1);
        let next_hcg = self.resolve_hcg(gain);
        self.write_reg(reg::REGHOLD, 0x01)?;
        self.write_u18_le(reg::SHS1_LO, shs1)?;
        self.write_reg(reg::FRSEL, self.frsel_byte(next_hcg))?;
        self.write_reg(reg::GAIN, gain)?;
        self.write_reg(reg::REGHOLD, 0x00)?;
        self.exposure_lines = exp;
        self.gain_0p3db = gain;
        self.hcg_active = next_hcg;
        Ok((exp, gain))
    }

    /// Enables or disables horizontal mirror (`CTRL07` bit 1) with rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg(reg::CTRL07, self.ctrl07_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`CTRL07` bit 0) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::CTRL07, self.ctrl07_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in pattern generator (`PGCTRL`, `0x308C`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::PGCTRL, pattern.reg_value())?;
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

    fn write_u18_le(&mut self, lo_reg: u16, value: u32) -> Result<()> {
        let masked = value & 0x0003_FFFF;
        self.write_reg(lo_reg, (masked & 0xFF) as u8)?;
        self.write_reg(lo_reg + 1, ((masked >> 8) & 0xFF) as u8)?;
        self.write_reg(lo_reg + 2, ((masked >> 16) & 0x03) as u8)
    }
}

impl<I: I2c> CameraControl for Imx462<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx462::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx462::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx462::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx462::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx462::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx462::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx462::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx462<I> {
    /// Async twin of [`chip_id_reg`](Self::chip_id_reg).
    pub async fn chip_id_reg_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::CHIP_ID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.chip_id_reg_async().await?;
        if (id & CHIP_ID_MASK) != CHIP_ID_EXPECTED {
            return Err(Status::NO_DEVICE);
        }
        let _ = self.read_reg_async(reg::STANDBY).await?;
        Ok(id)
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
        self.exposure_lines = self.clamped_exposure(info.default_vmax - EXPOSURE_MARGIN);
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg_async(reg::ADBIT, self.config.bit_depth.adbit())
            .await?;
        self.write_u16_le_async(reg::CSI_DT_FMT_LO, self.config.bit_depth.csi_dt_fmt())
            .await?;
        self.write_u16_le_async(reg::BLKLEVEL_LO, self.config.bit_depth.blklevel())
            .await?;
        self.write_reg_async(reg::PHY_LANE_NUM, self.config.lanes.reg_code())
            .await?;
        self.write_reg_async(reg::CSI_LANE_MODE, self.config.lanes.reg_code())
            .await?;
        self.write_u16_le_async(reg::X_OUT_SIZE_LO, info.width)
            .await?;
        self.write_u16_le_async(reg::Y_OUT_SIZE_LO, info.height)
            .await?;
        self.write_u16_le_async(reg::HMAX_LO, info.hmax).await?;
        self.write_u18_le_async(reg::VMAX_LO, u32::from(self.vmax))
            .await?;
        self.write_u18_le_async(reg::SHS1_LO, self.shs1()).await?;
        self.write_reg_async(reg::CTRL07, self.ctrl07_byte())
            .await?;
        self.write_reg_async(reg::FRSEL, self.frsel_byte(self.hcg_active))
            .await?;
        self.write_reg_async(reg::GAIN, self.gain_0p3db).await?;
        self.write_reg_async(reg::PGCTRL, TestPattern::Disabled.reg_value())
            .await?;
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
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_0p3db = 0;
        self.hcg_active = self.resolve_hcg(0);
        self.streaming = false;
        self.write_reg_async(reg::CTRL07, self.ctrl07_byte())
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
        let shs1 = self.shs1();
        let res = async {
            self.write_reg_async(reg::REGHOLD, 0x01).await?;
            self.write_u18_le_async(reg::VMAX_LO, u32::from(clamped))
                .await?;
            self.write_u18_le_async(reg::SHS1_LO, shs1).await?;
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
        let shs1 = u32::from(self.vmax).saturating_sub(u32::from(clamped) + 1);
        self.write_u18_le_async(reg::SHS1_LO, shs1).await?;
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
            self.write_reg_async(reg::FRSEL, self.frsel_byte(next_hcg))
                .await?;
            self.write_reg_async(reg::GAIN, clamped).await?;
            self.write_reg_async(reg::REGHOLD, 0x00).await?;
            self.hcg_active = next_hcg;
        } else {
            self.write_reg_async(reg::GAIN, clamped).await?;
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
            .write_reg_async(reg::FRSEL, self.frsel_byte(next_hcg))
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
        let shs1 = u32::from(self.vmax).saturating_sub(u32::from(exp) + 1);
        let next_hcg = self.resolve_hcg(gain);
        self.write_reg_async(reg::REGHOLD, 0x01).await?;
        self.write_u18_le_async(reg::SHS1_LO, shs1).await?;
        self.write_reg_async(reg::FRSEL, self.frsel_byte(next_hcg))
            .await?;
        self.write_reg_async(reg::GAIN, gain).await?;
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
        let res = self.write_reg_async(reg::CTRL07, self.ctrl07_byte()).await;
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg_async(reg::CTRL07, self.ctrl07_byte()).await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::PGCTRL, pattern.reg_value())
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

    async fn write_u16_le_async(&mut self, lo_reg: u16, value: u16) -> Result<()> {
        let [lo, hi] = value.to_le_bytes();
        self.write_reg_async(lo_reg, lo).await?;
        self.write_reg_async(lo_reg + 1, hi).await
    }

    async fn write_u18_le_async(&mut self, lo_reg: u16, value: u32) -> Result<()> {
        let masked = value & 0x0003_FFFF;
        self.write_reg_async(lo_reg, (masked & 0xFF) as u8).await?;
        self.write_reg_async(lo_reg + 1, ((masked >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(lo_reg + 2, ((masked >> 16) & 0x03) as u8)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx462<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx462::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx462::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx462::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx462::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx462::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx462::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx462::set_vflip_async(self, flip).await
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
        let fhd60 = Mode::Fhd1920x1080Fps60.info();
        assert_eq!(fhd60.max_fps_x10(), 600);
        assert_eq!(fhd60.vmax_for_fps_x10(300), Some(2_250));
        assert_eq!(fhd60.frame_rate_hz_x10(2_250), 300);
        assert_eq!(fhd60.vmax_for_fps_x10(0), None);
        // 270 lines @ 2200 / 148.5 MHz = 4_000 us exact
        assert_eq!(fhd60.lines_to_exposure_us(270), 4_000);
        assert_eq!(fhd60.exposure_us_to_lines(4_000), 270);

        let fhd30 = Mode::Fhd1920x1080Fps30.info();
        assert_eq!(fhd30.max_fps_x10(), 300);

        let hd60 = Mode::Hd1280x720Fps60.info();
        assert_eq!(hd60.max_fps_x10(), 600);

        let hd120 = Mode::Hd1280x720Fps120.info();
        assert_eq!(hd120.max_fps_x10(), 1_200);
        assert_eq!(hd120.lines_to_exposure_us(360), 4_000);
        assert_eq!(hd120.exposure_us_to_lines(4_000), 360);

        // 0.3 dB gain conversion (20 steps = 6.0 dB = 2.0x)
        assert_eq!(gain_q8_to_0p3db(0), 0);
        assert_eq!(gain_q8_to_0p3db(256), 0);
        assert_eq!(gain_q8_to_0p3db(512), 20);
        assert_eq!(gain_q8_to_0p3db(1_024), 40);
        assert_eq!(gain_q8_to_0p3db(2_048), 60);
        assert_eq!(gain_0p3db_to_q8(0), 256);
        assert_eq!(gain_0p3db_to_q8(20), 512);
        assert_eq!(gain_0p3db_to_q8(40), 1_024);
        assert_eq!(gain_0p3db_to_q8(60), 2_048);
        assert_eq!(gain_0p3db_to_q8(GAIN_MAX_0P3DB), u16::MAX);
    }
}
