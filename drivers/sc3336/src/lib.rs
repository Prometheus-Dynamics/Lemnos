//! Generic, board-agnostic SmartSens SC3336 3 MP (`2304x1296`) low-light 2-lane MIPI-CSI
//! CMOS image sensor driver over SCCB / I2C (`0x30` default / `0x32` alternate address, 16-bit
//! big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports `Qhd2304x1296Fps30`, `Fhd1920x1080Fps30`, and `Hd1280x720Fps60` 10-bit RAW (`Raw10`)
//! modes, chip ID verification (`0x3107 == 0x9C`, `0x3108 == 0x42`), pure-32-bit `VTS` frame-rate
//! & 3-byte half-line manual exposure (`0x3E00..=0x3E02`), coarse/fine analog gain (`0x3E08` /
//! `0x3E09`), atomic group hold (`0x3812`), HFLIP/VFLIP (`0x3221`), colorbar test pattern
//! (`0x4501`), and caller-supplied board register tables via [`Sc3336::init_with_table`]. Operates
//! purely in `#![no_std]` with zero floating-point codegen, zero `__udivdi3`, and zero
//! steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x0100`, `0x0103`, `0x3107..=0x3108`, `0x3208..=0x320F`, `0x3221`,
//! `0x3812`, `0x3E00..=0x3E02`, `0x3E08..=0x3E09`, `0x4501`), half-line exposure packing, and
//! coarse/fine analog gain encoding are transcribed from the SmartSens SC3336 datasheet and
//! open-source Linux V4L2 SmartSens drivers.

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

/// Default 7-bit I2C / SCCB address of the SmartSens SC3336 (`0x30`).
pub const DEFAULT_ADDRESS: u8 = 0x30;
/// Alternate 7-bit I2C / SCCB address when `SID` is pulled high (`0x32`).
pub const ALT_ADDRESS: u8 = 0x32;

/// Expected 16-bit product ID (`CHIP_ID_HI 0x3107 = 0x9C`, `CHIP_ID_LO 0x3108 = 0x42`).
pub const CHIP_ID: u16 = 0x9C42;

/// Full active pixel array width (`2304`).
pub const ARRAY_WIDTH: u16 = 2_304;
/// Full active pixel array height (`1296`).
pub const ARRAY_HEIGHT: u16 = 1_296;

/// Full-resolution 3 MP (`2304x1296` @ 30 FPS) pixel clock rate (`101.25 MHz = 16 * 15_625 * 405`).
pub const PIXEL_RATE_3MP_HZ: u32 = 101_250_000;
/// Cropped 1080p30 / 720p60 pixel clock rate (`74.25 MHz = 16 * 15_625 * 297`).
pub const PIXEL_RATE_FHD_HZ: u32 = 74_250_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x320E`/`0x320F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum whole-line exposure (`2` lines = `4` half-lines).
pub const EXPOSURE_MIN: u16 = 2;
/// Required margin between `VTS` and maximum exposure in whole lines (`6`).
pub const EXPOSURE_MARGIN: u16 = 6;

/// Coarse analog gain octave codes (`0x3E08`): `1x`, `2x`, `4x`, `8x`, `16x`.
pub const COARSE_GAIN_1X: u8 = 0x03;
pub const COARSE_GAIN_16X: u8 = 0x3F;
/// Fine analog gain range (`0x3E09`): `0x40` = `1.0x` .. `0x7F` = `127/64x`.
pub const FINE_GAIN_MIN: u8 = 0x40;
pub const FINE_GAIN_MAX: u8 = 0x7F;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// `FLIP_MIRROR` (`0x3221`) horizontal mirror & vertical flip bitmasks.
const MIRROR_MASK: u8 = 0x06;
const FLIP_MASK: u8 = 0x60;
/// `GROUP_HOLD` (`0x3812`) start & launch opcodes.
const GROUP_HOLD_START: u8 = 0x00;
const GROUP_HOLD_LAUNCH: u8 = 0x30;

/// SmartSens SC3336 16-bit big-endian SCCB register map.
pub mod reg {
    /// Mode select (`0x00` = software standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Product ID high byte (`0x9C`).
    pub const CHIP_ID_HI: u16 = 0x3107;
    /// Product ID low byte (`0x42`).
    pub const CHIP_ID_LO: u16 = 0x3108;
    /// Output window width high byte.
    pub const WIN_WIDTH_HI: u16 = 0x3208;
    /// Output window height high byte.
    pub const WIN_HEIGHT_HI: u16 = 0x320A;
    /// Horizontal total size (`HTS`) high byte.
    pub const HTS_HI: u16 = 0x320C;
    /// Vertical total size (`VTS`) high byte (15-bit).
    pub const VTS_HI: u16 = 0x320E;
    /// Horizontal mirror (`0x06`) and vertical flip (`0x60`) control.
    pub const FLIP_MIRROR: u16 = 0x3221;
    /// Atomic register group hold (`0x00` = hold, `0x30` = launch).
    pub const GROUP_HOLD: u16 = 0x3812;
    /// Manual exposure high byte (`[3:0] = half_lines[15:12]`).
    pub const EXPOSURE_HI: u16 = 0x3E00;
    /// Manual exposure middle byte (`half_lines[11:4]`).
    pub const EXPOSURE_MID: u16 = 0x3E01;
    /// Manual exposure low byte (`[7:4] = half_lines[3:0]`).
    pub const EXPOSURE_LO: u16 = 0x3E02;
    /// Coarse octave analog gain (`0x03` = 1x, `0x07` = 2x, `0x0F` = 4x, `0x1F` = 8x, `0x3F` = 16x).
    pub const ANA_GAIN_COARSE: u16 = 0x3E08;
    /// Fine linear `1/64x` analog gain (`0x40` = 1.0x .. `0x7F` = 127/64x).
    pub const ANA_GAIN_FINE: u16 = 0x3E09;
    /// Built-in test pattern control (`0x00` = disabled, `0x08` = color bars).
    pub const TEST_PATTERN: u16 = 0x4501;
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

/// Coarse and fine analog gain register pair (`0x3E08`, `0x3E09`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AnalogGain {
    /// Coarse octave code (`0x03`, `0x07`, `0x0F`, `0x1F`, or `0x3F`).
    pub coarse: u8,
    /// Fine `1/64x` mantissa (`0x40..=0x7F`).
    pub fine: u8,
}

impl AnalogGain {
    /// Unity (`1.0x`) analog gain (`coarse = 0x03`, `fine = 0x40`).
    pub const UNITY: Self = Self {
        coarse: COARSE_GAIN_1X,
        fine: FINE_GAIN_MIN,
    };

    /// Maximum analog gain (`31.75x`, `coarse = 0x3F`, `fine = 0x7F`).
    pub const MAX: Self = Self {
        coarse: COARSE_GAIN_16X,
        fine: FINE_GAIN_MAX,
    };

    /// Creates a gain pair clamped to valid SC3336 coarse octave and fine mantissa values.
    pub const fn new(coarse: u8, fine: u8) -> Self {
        let norm_coarse = normalize_coarse(coarse);
        let norm_fine = if fine < FINE_GAIN_MIN {
            FINE_GAIN_MIN
        } else if fine > FINE_GAIN_MAX {
            FINE_GAIN_MAX
        } else {
            fine
        };
        Self {
            coarse: norm_coarse,
            fine: norm_fine,
        }
    }

    /// Converts this coarse/fine register pair into a Q8.8 linear gain multiplier (`256` = `1.0x`).
    pub const fn to_q8(self) -> u16 {
        sc_again_to_gain_q8(self)
    }
}

impl Default for AnalogGain {
    fn default() -> Self {
        Self::UNITY
    }
}

/// Sensor RAW output format (`Raw10` over 2-lane MIPI CSI-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 10-bit RAW Bayer (`RAW10`, MIPI CSI-2 data type `0x2B`).
    #[default]
    Raw10,
}

/// Built-in SC3336 test pattern modes (`reg::TEST_PATTERN`, `0x4501`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout (`0x00`).
    #[default]
    Disabled,
    /// Vertical 8-bar color bars (`0x08`).
    ColorBars,
}

impl TestPattern {
    const fn reg_code(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::ColorBars => 0x08,
        }
    }
}

/// Built-in SmartSens SC3336 2-lane MIPI RAW10 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 3 MP `2304x1296` @ 30.0 FPS (`101.25 MHz`, `HTS = 2500`, `VTS = 1350`).
    #[default]
    Qhd2304x1296Fps30,
    /// Cropped 1080p `1920x1080` @ 30.0 FPS (`74.25 MHz`, `HTS = 2200`, `VTS = 1125`).
    Fhd1920x1080Fps30,
    /// Cropped 720p `1280x720` @ 60.0 FPS (`74.25 MHz`, `HTS = 1650`, `VTS = 750`).
    Hd1280x720Fps60,
}

impl Mode {
    /// Returns the mode's timing and window metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qhd2304x1296Fps30 => ModeInfo {
                width: 2_304,
                height: 1_296,
                hts: 2_500,
                default_vts: 1_350,
                min_vts: 1_350,
                pixel_rate_hz: PIXEL_RATE_3MP_HZ,
            },
            Self::Fhd1920x1080Fps30 => ModeInfo {
                width: 1_920,
                height: 1_080,
                hts: 2_200,
                default_vts: 1_125,
                min_vts: 1_125,
                pixel_rate_hz: PIXEL_RATE_FHD_HZ,
            },
            Self::Hd1280x720Fps60 => ModeInfo {
                width: 1_280,
                height: 720,
                hts: 1_650,
                default_vts: 750,
                min_vts: 750,
                pixel_rate_hz: PIXEL_RATE_FHD_HZ,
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
    /// Horizontal total size (`HTS`) in pixel clocks.
    pub hts: u16,
    /// Default vertical total size (`VTS`) in lines.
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_3MP_HZ {
            // 101_250_000 = 16 * 15_625 * 405
            div_u64_by_u16(div_u64_by_u16(rounded >> 4, 15_625), 405)
        } else if self.pixel_rate_hz == PIXEL_RATE_FHD_HZ {
            // 74_250_000 = 16 * 15_625 * 297
            div_u64_by_u16(div_u64_by_u16(rounded >> 4, 15_625), 297)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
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
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `VTS_MAX`.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - EXPOSURE_MARGIN, 2)`
    /// and never stretches frame duration during auto-exposure updates.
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
        while lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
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

const _: () = {
    let qhd30 = Mode::Qhd2304x1296Fps30.info();
    assert!(qhd30.frame_period_us(qhd30.default_vts) == 33_333);
    assert!(qhd30.budget_capped_exposure_lines(qhd30.default_vts, u32::MAX, 0) == 1_344);
    assert!(qhd30.max_exposure_us(qhd30.default_vts, 0) == 33_185);
    assert!(qhd30.max_exposure_us(qhd30.default_vts, 2_000) <= 31_333);
    assert!(
        qhd30.budget_capped_exposure_lines(qhd30.default_vts, 10_000, u32::MAX) == EXPOSURE_MIN
    );

    let fhd30 = Mode::Fhd1920x1080Fps30.info();
    assert!(fhd30.frame_period_us(fhd30.default_vts) == 33_333);
    assert!(fhd30.max_exposure_us(fhd30.default_vts, 0) == 33_156);

    let hd60 = Mode::Hd1280x720Fps60.info();
    assert!(hd60.frame_period_us(hd60.default_vts) == 16_667);
    assert!(hd60.budget_capped_exposure_lines(hd60.default_vts, u32::MAX, 0) == 744);
    assert!(hd60.max_exposure_us(hd60.default_vts, 0) == 16_533);
};

const fn normalize_coarse(coarse: u8) -> u8 {
    if coarse >= 0x3F {
        0x3F
    } else if coarse >= 0x1F {
        0x1F
    } else if coarse >= 0x0F {
        0x0F
    } else if coarse >= 0x07 {
        0x07
    } else {
        0x03
    }
}

const fn coarse_octave(coarse: u8) -> u32 {
    match normalize_coarse(coarse) {
        0x3F => 4,
        0x1F => 3,
        0x0F => 2,
        0x07 => 1,
        _ => 0,
    }
}

const fn octave_to_coarse(oct: u32) -> u8 {
    match oct {
        0 => 0x03,
        1 => 0x07,
        2 => 0x0F,
        3 => 0x1F,
        _ => 0x3F,
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`) into SC3336 coarse (`0x3E08`) and
/// fine (`0x3E09`, `0x40..=0x7F`) analog gain registers using pure 32-bit integer arithmetic.
pub const fn gain_q8_to_sc_again(gain_q8: u16) -> AnalogGain {
    if gain_q8 <= 256 {
        return AnalogGain::UNITY;
    }
    let target = gain_q8 as u32;
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while oct < 4 && (base << 1) <= target {
        oct += 1;
        base <<= 1;
    }
    let shift = oct + 2;
    let half = 1u32 << (shift - 1);
    let fine = (target + half) >> shift;
    if fine >= 0x80 {
        if oct < 4 {
            AnalogGain {
                coarse: octave_to_coarse(oct + 1),
                fine: FINE_GAIN_MIN,
            }
        } else {
            AnalogGain::MAX
        }
    } else {
        let clamped_fine = if fine < FINE_GAIN_MIN as u32 {
            FINE_GAIN_MIN
        } else {
            fine as u8
        };
        AnalogGain {
            coarse: octave_to_coarse(oct),
            fine: clamped_fine,
        }
    }
}

/// Converts SC3336 coarse/fine analog gain registers back into Q8.8 linear gain (`256` = `1.0x`).
pub const fn sc_again_to_gain_q8(gain: AnalogGain) -> u16 {
    let norm = AnalogGain::new(gain.coarse, gain.fine);
    let oct = coarse_octave(norm.coarse);
    let q8 = (norm.fine as u32) << (oct + 2);
    if q8 > u16::MAX as u32 {
        u16::MAX
    } else {
        q8 as u16
    }
}

/// Static sensor hardware configuration for [`Sc3336::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit SCCB / I2C address (`0x30` default, `0x32` alternate).
    pub address: u8,
    /// Output RAW pixel format (`Raw10`).
    pub format: PixelFormat,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            format: PixelFormat::Raw10,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and RAW10 defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            format: PixelFormat::Raw10,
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

/// Generic SmartSens SC3336 3 MP low-light 2-lane MIPI-CSI camera sensor driver.
#[derive(Debug)]
pub struct Sc3336<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gain: AnalogGain,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Sc3336<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Qhd2304x1296Fps30.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain: AnalogGain::UNITY,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x30`, RAW10 defaults).
    pub const fn with_default_address(bus: I) -> Self {
        Self::with_fixed_address(bus, DEFAULT_ADDRESS)
    }

    /// Creates a driver at [`ALT_ADDRESS`] (`0x32`, RAW10 defaults).
    pub const fn with_alt_address(bus: I) -> Self {
        Self::with_fixed_address(bus, ALT_ADDRESS)
    }

    const fn with_fixed_address(bus: I, address: u8) -> Self {
        let mode = Mode::Qhd2304x1296Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address,
                format: PixelFormat::Raw10,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain: AnalogGain::UNITY,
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

    /// Returns the configured [`PixelFormat`].
    pub const fn format(&self) -> PixelFormat {
        self.config.format
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current vertical total size (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts)
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Returns the current manual exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current coarse/fine [`AnalogGain`] pair.
    pub const fn gain(&self) -> AnalogGain {
        self.gain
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

    const fn flip_byte(&self) -> u8 {
        let mut b = 0u8;
        if self.hflip {
            b |= MIRROR_MASK;
        }
        if self.vflip {
            b |= FLIP_MASK;
        }
        b
    }
}

impl<I> SensorTimingInfo for Sc3336<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_3MP_HZ => (24_000_000, 135, 2, 16),
            PIXEL_RATE_FHD_HZ => (24_000_000, 99, 2, 16),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.format {
            PixelFormat::Raw10 => 10,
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
            lanes: 2,
        }
    }
}

impl<I: I2c> Sc3336<I> {
    /// Reads and verifies the 16-bit chip ID (`0x3107 == 0x9C`, `0x3108 == 0x42`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_u16_be(reg::CHIP_ID_HI)?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Probes, issues a software reset, programs output window, `HTS`/`VTS`, default exposure,
    /// unity coarse/fine gain, flips, test pattern off, and leaves the sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::MODE_SELECT, 0x00)?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain = AnalogGain::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_u16_be(reg::WIN_WIDTH_HI, info.width)?;
        self.write_u16_be(reg::WIN_HEIGHT_HI, info.height)?;
        self.write_u16_be(reg::HTS_HI, info.hts)?;
        self.write_u16_be(reg::VTS_HI, self.vts)?;
        self.write_exposure_regs(self.exposure_lines)?;
        self.write_gain_regs(self.gain)?;
        self.write_reg(reg::FLIP_MIRROR, self.flip_byte())?;
        self.write_reg(reg::TEST_PATTERN, TestPattern::Disabled.reg_code())?;
        self.configured = true;
        Ok(())
    }

    /// Probes, resets, replays a caller-supplied register table verbatim, applies `mode` metadata
    /// and flips, and leaves the sensor in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain = AnalogGain::UNITY;
        self.streaming = false;
        self.write_reg(reg::FLIP_MIRROR, self.flip_byte())?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.configured = true;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`MODE_SELECT = 0x01`).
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

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`, updating `VTS`
    /// and re-clamped exposure atomically via `GROUP_HOLD` (`0x3812`).
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        let prev_vts = self.vts;
        let prev_exp = self.exposure_lines;
        self.vts = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let res = self
            .write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)
            .and_then(|()| self.write_u16_be(reg::VTS_HI, clamped))
            .and_then(|()| self.write_exposure_regs(new_exp))
            .and_then(|()| self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH));
        if res.is_err() {
            self.vts = prev_vts;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
    }

    /// Adjusts `VTS` for target `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets manual exposure in whole lines (`0x3E00..=0x3E02`, packed in half-lines).
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_exposure_regs(clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin. Returns written lines.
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

    /// Sets coarse (`0x3E08`) and fine (`0x3E09`) analog gain directly.
    pub fn set_analog_gain(&mut self, gain: AnalogGain) -> Result<AnalogGain> {
        let norm = AnalogGain::new(gain.coarse, gain.fine);
        self.write_gain_regs(norm)?;
        self.gain = norm;
        Ok(norm)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let pair = gain_q8_to_sc_again(gain_q8);
        let applied = self.set_analog_gain(pair)?;
        Ok(applied.to_q8())
    }

    /// Atomically updates manual exposure lines and coarse/fine analog gain via `GROUP_HOLD`.
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain: AnalogGain,
    ) -> Result<(u16, AnalogGain)> {
        let exp = self.clamped_exposure(lines);
        let norm = AnalogGain::new(gain.coarse, gain.fine);
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)?;
        self.write_exposure_regs(exp)?;
        self.write_gain_regs(norm)?;
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)?;
        self.exposure_lines = exp;
        self.gain = norm;
        Ok((exp, norm))
    }

    /// Enables or disables horizontal mirror (`FLIP_MIRROR`, `0x3221` mask `0x06`) with rollback.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg(reg::FLIP_MIRROR, self.flip_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`FLIP_MIRROR`, `0x3221` mask `0x60`) with rollback.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::FLIP_MIRROR, self.flip_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in colorbar test pattern (`TEST_PATTERN`, `0x4501`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN, pattern.reg_code())?;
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

    fn read_u16_be(&mut self, hi_reg: u16) -> Result<u16> {
        let hi = self.read_reg(hi_reg)?;
        let lo = self.read_reg(hi_reg + 1)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    fn write_u16_be(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_reg, hi)?;
        self.write_reg(hi_reg + 1, lo)
    }

    fn write_exposure_regs(&mut self, lines: u16) -> Result<()> {
        let half_lines = u32::from(lines) << 1;
        self.write_reg(reg::EXPOSURE_HI, ((half_lines >> 12) & 0x0F) as u8)?;
        self.write_reg(reg::EXPOSURE_MID, ((half_lines >> 4) & 0xFF) as u8)?;
        self.write_reg(reg::EXPOSURE_LO, ((half_lines & 0x0F) << 4) as u8)
    }

    fn write_gain_regs(&mut self, gain: AnalogGain) -> Result<()> {
        self.write_reg(reg::ANA_GAIN_COARSE, gain.coarse)?;
        self.write_reg(reg::ANA_GAIN_FINE, gain.fine)
    }
}

impl<I: I2c> CameraControl for Sc3336<I> {
    fn stream_on(&mut self) -> Result<()> {
        Sc3336::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Sc3336::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Sc3336::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Sc3336::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Sc3336::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Sc3336::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Sc3336::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Sc3336<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc3336::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc3336::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc3336::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Sc3336<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc3336::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Sc3336::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Sc3336<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_u16_be_async(reg::CHIP_ID_HI).await?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain = AnalogGain::UNITY;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_u16_be_async(reg::WIN_WIDTH_HI, info.width)
            .await?;
        self.write_u16_be_async(reg::WIN_HEIGHT_HI, info.height)
            .await?;
        self.write_u16_be_async(reg::HTS_HI, info.hts).await?;
        self.write_u16_be_async(reg::VTS_HI, self.vts).await?;
        self.write_exposure_regs_async(self.exposure_lines).await?;
        self.write_gain_regs_async(self.gain).await?;
        self.write_reg_async(reg::FLIP_MIRROR, self.flip_byte())
            .await?;
        self.write_reg_async(reg::TEST_PATTERN, TestPattern::Disabled.reg_code())
            .await?;
        self.configured = true;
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
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain = AnalogGain::UNITY;
        self.streaming = false;
        self.write_reg_async(reg::FLIP_MIRROR, self.flip_byte())
            .await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.configured = true;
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
        let prev_vts = self.vts;
        let prev_exp = self.exposure_lines;
        self.vts = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let res = async {
            self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
                .await?;
            self.write_u16_be_async(reg::VTS_HI, clamped).await?;
            self.write_exposure_regs_async(new_exp).await?;
            self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
                .await
        }
        .await;
        if res.is_err() {
            self.vts = prev_vts;
            self.exposure_lines = prev_exp;
        }
        res.map(|()| clamped)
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

    /// Async twin of [`set_analog_gain`](Self::set_analog_gain).
    pub async fn set_analog_gain_async(&mut self, gain: AnalogGain) -> Result<AnalogGain> {
        let norm = AnalogGain::new(gain.coarse, gain.fine);
        self.write_gain_regs_async(norm).await?;
        self.gain = norm;
        Ok(norm)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let pair = gain_q8_to_sc_again(gain_q8);
        let applied = self.set_analog_gain_async(pair).await?;
        Ok(applied.to_q8())
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain: AnalogGain,
    ) -> Result<(u16, AnalogGain)> {
        let exp = self.clamped_exposure(lines);
        let norm = AnalogGain::new(gain.coarse, gain.fine);
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
            .await?;
        self.write_exposure_regs_async(exp).await?;
        self.write_gain_regs_async(norm).await?;
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
            .await?;
        self.exposure_lines = exp;
        self.gain = norm;
        Ok((exp, norm))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_reg_async(reg::FLIP_MIRROR, self.flip_byte())
            .await;
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self
            .write_reg_async(reg::FLIP_MIRROR, self.flip_byte())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::TEST_PATTERN, pattern.reg_code())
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

    async fn read_u16_be_async(&mut self, hi_reg: u16) -> Result<u16> {
        let hi = self.read_reg_async(hi_reg).await?;
        let lo = self.read_reg_async(hi_reg + 1).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    async fn write_u16_be_async(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_reg, hi).await?;
        self.write_reg_async(hi_reg + 1, lo).await
    }

    async fn write_exposure_regs_async(&mut self, lines: u16) -> Result<()> {
        let half_lines = u32::from(lines) << 1;
        self.write_reg_async(reg::EXPOSURE_HI, ((half_lines >> 12) & 0x0F) as u8)
            .await?;
        self.write_reg_async(reg::EXPOSURE_MID, ((half_lines >> 4) & 0xFF) as u8)
            .await?;
        self.write_reg_async(reg::EXPOSURE_LO, ((half_lines & 0x0F) << 4) as u8)
            .await
    }

    async fn write_gain_regs_async(&mut self, gain: AnalogGain) -> Result<()> {
        self.write_reg_async(reg::ANA_GAIN_COARSE, gain.coarse)
            .await?;
        self.write_reg_async(reg::ANA_GAIN_FINE, gain.fine).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Sc3336<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Sc3336::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Sc3336::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Sc3336::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Sc3336::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Sc3336::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Sc3336::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Sc3336::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Sc3336<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc3336::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc3336::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc3336::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Sc3336<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc3336::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Sc3336::set_vts_async(self, vts).await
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
    fn mode_fps_exposure_and_coarse_fine_gain_are_exact_integer() {
        let qhd30 = Mode::Qhd2304x1296Fps30.info();
        assert_eq!(qhd30.width, ARRAY_WIDTH);
        assert_eq!(qhd30.height, ARRAY_HEIGHT);
        assert_eq!(qhd30.max_fps_x10(), 300);
        assert_eq!(qhd30.vts_for_fps_x10(150), Some(2_700));
        assert_eq!(qhd30.frame_rate_hz_x10(2_700), 150);
        assert_eq!(qhd30.vts_for_fps_x10(0), None);
        // 162 lines @ 2500 / 101.25 MHz = 4_000 us exact
        assert_eq!(qhd30.lines_to_exposure_us(162), 4_000);
        assert_eq!(qhd30.exposure_us_to_lines(4_000), 162);

        let fhd30 = Mode::Fhd1920x1080Fps30.info();
        assert_eq!(fhd30.max_fps_x10(), 300);
        assert_eq!(fhd30.vts_for_fps_x10(150), Some(2_250));
        assert_eq!(fhd30.frame_rate_hz_x10(2_250), 150);
        // 135 lines @ 2200 / 74.25 MHz = 4_000 us exact
        assert_eq!(fhd30.lines_to_exposure_us(135), 4_000);
        assert_eq!(fhd30.exposure_us_to_lines(4_000), 135);

        let hd60 = Mode::Hd1280x720Fps60.info();
        assert_eq!(hd60.max_fps_x10(), 600);
        // 180 lines @ 1650 / 74.25 MHz = 4_000 us exact
        assert_eq!(hd60.lines_to_exposure_us(180), 4_000);
        assert_eq!(hd60.exposure_us_to_lines(4_000), 180);

        // Coarse + fine analog gain encoding
        assert_eq!(gain_q8_to_sc_again(0), AnalogGain::UNITY);
        assert_eq!(gain_q8_to_sc_again(256), AnalogGain::UNITY);
        assert_eq!(
            gain_q8_to_sc_again(384),
            AnalogGain {
                coarse: 0x03,
                fine: 0x60
            }
        );
        assert_eq!(
            gain_q8_to_sc_again(512),
            AnalogGain {
                coarse: 0x07,
                fine: 0x40
            }
        );
        assert_eq!(
            gain_q8_to_sc_again(1_024),
            AnalogGain {
                coarse: 0x0F,
                fine: 0x40
            }
        );
        assert_eq!(
            gain_q8_to_sc_again(4_096),
            AnalogGain {
                coarse: 0x3F,
                fine: 0x40
            }
        );
        assert_eq!(gain_q8_to_sc_again(u16::MAX), AnalogGain::MAX);
        assert_eq!(sc_again_to_gain_q8(AnalogGain::UNITY), 256);
        assert_eq!(
            sc_again_to_gain_q8(AnalogGain {
                coarse: 0x03,
                fine: 0x60
            }),
            384
        );
        assert_eq!(
            sc_again_to_gain_q8(AnalogGain {
                coarse: 0x0F,
                fine: 0x40
            }),
            1_024
        );
        assert_eq!(sc_again_to_gain_q8(AnalogGain::MAX), 8_128);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes() {
        for mode in [
            Mode::Qhd2304x1296Fps30,
            Mode::Fhd1920x1080Fps30,
            Mode::Hd1280x720Fps60,
        ] {
            let info = mode.info();
            let vts = info.default_vts;
            let period_us = info.frame_period_us(vts);
            let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
            assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
            assert_eq!(
                info.max_exposure_us(vts, 0),
                info.lines_to_exposure_us(lines_0)
            );

            let guard_us = 1_500;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 100_000, guard_us);
            let actual_us = info.lines_to_exposure_us(lines_guarded);
            assert!(actual_us <= period_us - guard_us);
            assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

            let small_lines = info.budget_capped_exposure_lines(vts, 4_000, guard_us);
            assert_eq!(small_lines, info.exposure_us_to_lines(4_000));

            assert_eq!(
                info.budget_capped_exposure_lines(vts, 10_000, period_us + 100),
                EXPOSURE_MIN
            );
            assert_eq!(
                info.budget_capped_exposure_lines(2, 10_000, 0),
                EXPOSURE_MIN
            );
        }
    }
}
