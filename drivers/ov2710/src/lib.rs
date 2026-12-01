//! Generic, board-agnostic OmniVision OV2710 2 MP (`1920x1080`) DVP / 1-lane MIPI-CSI CMOS
//! image sensor driver over SCCB / I2C (`0x36`, 16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports `Fhd1920x1080Fps30`, `Hd1280x720Fps60`, and `Vga640x480Fps120` modes across DVP or
//! MIPI output interfaces and `Raw10`/`Raw8` pixel formats, chip ID verification (`0x300A = 0x27`,
//! `0x300B = 0x10`), pure-32-bit `VTS` frame-rate & `0x3500..=0x3502` manual exposure control,
//! 9-bit octave-encoded analog gain (`0x350A..=0x350B`), atomic group hold (`0x3212`), HFLIP/VFLIP
//! (`0x3818` / `0x3621`), built-in colorbar test pattern (`0x503D`), and caller-supplied board
//! register tables via [`Ov2710::init_with_table`]. Operates purely in `#![no_std]` with zero
//! floating-point codegen, zero `__udivdi3`, and zero steady-state heap allocations. Implements
//! [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x3008`, `0x300A..=0x300B`, `0x3016..=0x3018`, `0x3212`, `0x3500..=0x3503`,
//! `0x350A..=0x350B`, `0x3621`, `0x3800..=0x380F`, `0x3818`, `0x4300`, `0x4800`, `0x503D`),
//! 20-bit exposure packing (`<< 4`), and 9-bit octave gain encoding are transcribed from the
//! OmniVision OV2710 datasheet and open-source Linux V4L2 OV2710/OV271x reference drivers.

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

/// Default 7-bit SCCB / I2C address of the OmniVision OV2710 (`0x36`, 8-bit `0x6C`/`0x6D`).
pub const DEFAULT_ADDRESS: u8 = 0x36;

/// Expected 16-bit product ID (`CHIP_ID_HI 0x300A = 0x27`, `CHIP_ID_LO 0x300B = 0x10`).
pub const CHIP_ID: u16 = 0x2710;

/// Full active pixel array width (`1920`).
pub const ARRAY_WIDTH: u16 = 1_920;
/// Full active pixel array height (`1080`).
pub const ARRAY_HEIGHT: u16 = 1_080;

/// Nominal 80 MHz pixel clock rate (`80_000_000 = 1024 * 15_625 * 5`).
pub const PIXEL_RATE_HZ: u32 = 80_000_000;

/// Maximum 16-bit vertical total size (`VTS`, `0x380E`/`0x380F`).
pub const VTS_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure in whole lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Maximum 9-bit octave-encoded analog gain register value (`0x01FF` = `62.0x`).
pub const GAIN_REG_MAX: u16 = 0x01FF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 5;

/// `SYS_CTRL0` (`0x3008`) bits.
const SYS_CTRL0_SW_RESET: u8 = 0x80;
const SYS_CTRL0_STANDBY: u8 = 0x42;
const SYS_CTRL0_STREAM: u8 = 0x02;

/// `AEC_PK_MANUAL` (`0x3503`): manual AEC (bit 0) + manual AGC (bit 1).
const MANUAL_AEC_AGC: u8 = 0x03;

/// `GROUP_ACCESS` (`0x3212`) opcodes for group 0.
const GROUP_START_0: u8 = 0x00;
const GROUP_END_0: u8 = 0x10;
const GROUP_LAUNCH_0: u8 = 0xA0;

/// `TIMING_TC_REG18` (`0x3818`) flip and subsampling bits.
const TC18_HFLIP_BIT: u8 = 0x40;
const TC18_VFLIP_BIT: u8 = 0x20;
const TC18_VSUB_BIT: u8 = 0x01;

/// `ANA_ARRAY_01` (`0x3621`) horizontal mirror alignment values.
const ANA_ARRAY_NORMAL: u8 = 0x04;
const ANA_ARRAY_HFLIP: u8 = 0x14;

/// OmniVision OV2710 16-bit big-endian SCCB register map.
pub mod reg {
    /// System control (`0x80` soft reset, `0x42` standby, `0x02` streaming).
    pub const SYS_CTRL0: u16 = 0x3008;
    /// Chip ID high byte (`0x27`).
    pub const CHIP_ID_HI: u16 = 0x300A;
    /// Chip ID low byte (`0x10`).
    pub const CHIP_ID_LO: u16 = 0x300B;
    /// DVP pad output enable 0 (`0x7F` for DVP, `0x00` for MIPI).
    pub const PAD_OUTPUT_ENABLE0: u16 = 0x3017;
    /// DVP pad output enable 1 (`0xFC` for DVP, `0x00` for MIPI).
    pub const PAD_OUTPUT_ENABLE1: u16 = 0x3018;
    /// Group parameter hold (`0x00` start, `0x10` end, `0xA0` launch).
    pub const GROUP_ACCESS: u16 = 0x3212;
    /// Manual exposure high byte (`raw_exp[19:16]`).
    pub const EXPOSURE_HI: u16 = 0x3500;
    /// Manual exposure middle byte (`raw_exp[15:8]`).
    pub const EXPOSURE_MID: u16 = 0x3501;
    /// Manual exposure low byte (`raw_exp[7:0]`, bits `[3:0]` fractional 1/16 line).
    pub const EXPOSURE_LO: u16 = 0x3502;
    /// AEC/AGC manual control (`0x03` = manual exposure & gain).
    pub const AEC_PK_MANUAL: u16 = 0x3503;
    /// 9-bit octave analog gain high byte (`bit 0` = `gain[8]`).
    pub const GAIN_HI: u16 = 0x350A;
    /// 9-bit octave analog gain low byte (`gain[7:0]`).
    pub const GAIN_LO: u16 = 0x350B;
    /// Analog array mirror control (`0x04` normal, `0x14` horizontal mirror).
    pub const ANA_ARRAY_01: u16 = 0x3621;
    /// Array horizontal start high byte.
    pub const TIMING_HS_HI: u16 = 0x3800;
    /// Array vertical start high byte.
    pub const TIMING_VS_HI: u16 = 0x3802;
    /// Input window width high byte.
    pub const TIMING_HW_HI: u16 = 0x3804;
    /// Input window height high byte.
    pub const TIMING_VH_HI: u16 = 0x3806;
    /// Output width high byte.
    pub const TIMING_DVP_HS_HI: u16 = 0x3808;
    /// Output height high byte.
    pub const TIMING_DVP_VS_HI: u16 = 0x380A;
    /// Horizontal total size (`HTS`) high byte.
    pub const TIMING_HTS_HI: u16 = 0x380C;
    /// Vertical total size (`VTS`) high byte.
    pub const TIMING_VTS_HI: u16 = 0x380E;
    /// Timing control (`bit 6` HFLIP, `bit 5` VFLIP, `bit 0` vertical subsample).
    pub const TIMING_TC_REG18: u16 = 0x3818;
    /// Output format formatter control (`0xF8` = RAW10, `0xF0` = RAW8).
    pub const FORMAT_CTRL: u16 = 0x4300;
    /// MIPI CSI-2 control (`0x04` free-running MIPI, `0x00` DVP / idle).
    pub const MIPI_CTRL_00: u16 = 0x4800;
    /// Pre-ISP test pattern generator (`0x00` off, `0x80` color bars, `0x81` random, `0x82` squares).
    pub const PRE_ISP_TEST: u16 = 0x503D;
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

/// Physical pixel output bus mode (`DVP` parallel vs `MIPI` 1-lane CSI-2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OutputInterface {
    /// Parallel DVP output (`PAD_OUTPUT_ENABLE0 = 0x7F`, `PAD_OUTPUT_ENABLE1 = 0xFC`).
    #[default]
    Dvp,
    /// 1-lane MIPI CSI-2 output (`MIPI_CTRL_00 = 0x04`, DVP pads tri-stated).
    Mipi,
}

impl OutputInterface {
    const fn pad_regs(self) -> (u8, u8, u8) {
        match self {
            Self::Dvp => (0x7F, 0xFC, 0x00),
            Self::Mipi => (0x00, 0x00, 0x04),
        }
    }
}

/// Sensor RAW output format (`reg::FORMAT_CTRL`, `0x4300`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 10-bit RAW Bayer (`0xF8`).
    #[default]
    Raw10,
    /// 8-bit RAW Bayer (`0xF0`).
    Raw8,
}

impl PixelFormat {
    const fn format_code(self) -> u8 {
        match self {
            Self::Raw10 => 0xF8,
            Self::Raw8 => 0xF0,
        }
    }
}

/// Built-in OV2710 pre-ISP test pattern modes (`reg::PRE_ISP_TEST`, `0x503D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout (`0x00`).
    #[default]
    Disabled,
    /// Standard vertical 8-bar color bars (`0x80`).
    ColorBars,
    /// Pseudo-random noise (`0x81`).
    RandomData,
    /// Checkerboard squares (`0x82`).
    Squares,
    /// Solid black image (`0x83`).
    BlackImage,
}

impl TestPattern {
    const fn reg_code(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::ColorBars => 0x80,
            Self::RandomData => 0x81,
            Self::Squares => 0x82,
            Self::BlackImage => 0x83,
        }
    }
}

/// Built-in OmniVision OV2710 operating modes at `80 MHz` pixel clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 1080p `1920x1080` @ 30.0 FPS (`HTS = 2400`, `VTS = 1111`).
    #[default]
    Fhd1920x1080Fps30,
    /// Cropped 720p `1280x720` @ 60.0 FPS (`HTS = 1600`, `VTS = 833`).
    Hd1280x720Fps60,
    /// Subsampled VGA `640x480` @ 120.0 FPS (`HTS = 1280`, `VTS = 521`).
    Vga640x480Fps120,
}

impl Mode {
    /// Returns the mode's timing and window metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Fhd1920x1080Fps30 => ModeInfo {
                x_start: 0,
                y_start: 0,
                in_width: 1_920,
                in_height: 1_080,
                width: 1_920,
                height: 1_080,
                hts: 2_400,
                default_vts: 1_111,
                min_vts: 1_111,
                pixel_rate_hz: PIXEL_RATE_HZ,
                vsub: false,
            },
            Self::Hd1280x720Fps60 => ModeInfo {
                x_start: 320,
                y_start: 180,
                in_width: 1_280,
                in_height: 720,
                width: 1_280,
                height: 720,
                hts: 1_600,
                default_vts: 833,
                min_vts: 833,
                pixel_rate_hz: PIXEL_RATE_HZ,
                vsub: false,
            },
            Self::Vga640x480Fps120 => ModeInfo {
                x_start: 320,
                y_start: 60,
                in_width: 1_280,
                in_height: 960,
                width: 640,
                height: 480,
                hts: 1_280,
                default_vts: 521,
                min_vts: 521,
                pixel_rate_hz: PIXEL_RATE_HZ,
                vsub: true,
            },
        }
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Array horizontal crop start.
    pub x_start: u16,
    /// Array vertical crop start.
    pub y_start: u16,
    /// Input window width before subsampling.
    pub in_width: u16,
    /// Input window height before subsampling.
    pub in_height: u16,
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
    /// Whether vertical 2x subsampling (`TIMING_TC_REG18` bit 0) is active.
    pub vsub: bool,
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            // 80_000_000 = 1024 * 15_625 * 5
            div_u64_by_u16(div_u64_by_u16(rounded >> 10, 15_625), 5)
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
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - EXPOSURE_MARGIN, 1)`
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
    let fhd = Mode::Fhd1920x1080Fps30.info();
    assert!(fhd.frame_period_us(fhd.default_vts) == 33_330);
    assert!(fhd.budget_capped_exposure_lines(fhd.default_vts, u32::MAX, 0) == 1_107);
    assert!(fhd.max_exposure_us(fhd.default_vts, 0) == 33_210);
    assert!(fhd.max_exposure_us(fhd.default_vts, 2_000) <= 31_330);
    assert!(fhd.budget_capped_exposure_lines(fhd.default_vts, 10_000, u32::MAX) == EXPOSURE_MIN);

    let hd = Mode::Hd1280x720Fps60.info();
    assert!(hd.frame_period_us(hd.default_vts) == 16_660);
    assert!(hd.max_exposure_us(hd.default_vts, 0) == 16_580);

    let vga = Mode::Vga640x480Fps120.info();
    assert!(vga.frame_period_us(vga.default_vts) == 8_336);
    assert!(vga.budget_capped_exposure_lines(vga.default_vts, u32::MAX, 0) == 517);
    assert!(vga.max_exposure_us(vga.default_vts, 0) == 8_272);
};

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into the OV2710's
/// 9-bit octave-encoded analog gain register (`0x350A[0]:0x350B[7:0]`, `0x0000..=0x01FF`).
///
/// Uses only 32-bit integer arithmetic (zero floats).
pub const fn gain_q8_to_ov_reg(gain_q8: u16) -> u16 {
    if gain_q8 <= 256 {
        return 0;
    }
    let target = gain_q8 as u32;
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while oct < 5 && (base << 1) <= target {
        oct += 1;
        base <<= 1;
    }
    // Each step in the 4-bit fractional mantissa equals `base / 16 = 16 << oct`.
    let step = 16u32 << oct;
    let delta = target.saturating_sub(base);
    let frac = (delta + (step / 2)) >> (oct + 4);
    let (final_oct, final_frac) = if frac >= 16 {
        if oct < 5 { (oct + 1, 0) } else { (5, 15) }
    } else {
        (oct, frac)
    };
    let oct_bits = ((1u32 << final_oct) - 1) << 4;
    (oct_bits | final_frac) as u16
}

/// Converts an OV2710 9-bit octave-encoded analog gain register (`0x0000..=0x01FF`) back into
/// a Q8.8 linear gain multiplier (`256` = `1.0x`, `0x01FF` = `62.0x` = `15_872`).
pub const fn ov_reg_to_gain_q8(reg: u16) -> u16 {
    let clamped = reg & GAIN_REG_MAX;
    let frac = (clamped & 0x0F) as u32;
    let mut mult = 16u32 + frac;
    let mut bit = 4u32;
    while bit <= 8 {
        if ((clamped >> bit) & 1) != 0 {
            mult <<= 1;
        }
        bit += 1;
    }
    // `mult` is in units of 1/16x, so multiply by 16 to express in Q8.8 (1/256x).
    let q8 = mult << 4;
    if q8 > u16::MAX as u32 {
        u16::MAX
    } else {
        q8 as u16
    }
}

/// Static sensor hardware configuration for [`Ov2710::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit SCCB / I2C address (`0x36` default).
    pub address: u8,
    /// Physical output interface (`Dvp` or `Mipi`).
    pub interface: OutputInterface,
    /// Output RAW pixel format (`Raw10` or `Raw8`).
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
            interface: OutputInterface::Dvp,
            format: PixelFormat::Raw10,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit SCCB `address` and DVP RAW10 defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            interface: OutputInterface::Dvp,
            format: PixelFormat::Raw10,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets output interface (`Dvp` or `Mipi`) and RAW format (`Raw10` or `Raw8`).
    pub const fn with_output(mut self, interface: OutputInterface, format: PixelFormat) -> Self {
        self.interface = interface;
        self.format = format;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic OmniVision OV2710 2 MP DVP / MIPI-CSI camera sensor driver.
#[derive(Debug)]
pub struct Ov2710<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gain_reg: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Ov2710<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Fhd1920x1080Fps30.info();
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_reg: 0,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x36`, DVP RAW10 defaults).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Fhd1920x1080Fps30.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                interface: OutputInterface::Dvp,
                format: PixelFormat::Raw10,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_reg: 0,
            hflip: false,
            vflip: false,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit SCCB / I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the configured [`OutputInterface`].
    pub const fn interface(&self) -> OutputInterface {
        self.config.interface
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

    /// Returns the current 9-bit octave analog gain register value (`0x0000..=0x01FF`).
    pub const fn gain_reg(&self) -> u16 {
        self.gain_reg
    }

    /// Returns whether horizontal mirror is enabled.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Returns whether vertical flip is enabled.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns whether sensor streaming is active.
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

    const fn tc18_byte(&self) -> u8 {
        let mut b = 0u8;
        if self.hflip {
            b |= TC18_HFLIP_BIT;
        }
        if self.vflip {
            b |= TC18_VFLIP_BIT;
        }
        if self.mode.vsub {
            b |= TC18_VSUB_BIT;
        }
        b
    }

    const fn ana_array_byte(&self) -> u8 {
        if self.hflip {
            ANA_ARRAY_HFLIP
        } else {
            ANA_ARRAY_NORMAL
        }
    }
}

impl<I> SensorTimingInfo for Ov2710<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_HZ => (24_000_000, 40, 3, 4),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.format {
            PixelFormat::Raw10 => 10,
            PixelFormat::Raw8 => 8,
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
            lanes: 1,
        }
    }
}

impl<I: I2c> Ov2710<I> {
    /// Reads and verifies the 16-bit chip ID (`0x300A = 0x27`, `0x300B = 0x10`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_u16_be(reg::CHIP_ID_HI)?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Probes, issues a software reset, programs output interface, RAW format, mode geometry,
    /// `HTS`/`VTS`, manual AEC/AGC, default exposure & unity gain, flips, and leaves the sensor
    /// in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_SW_RESET)?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_reg = 0;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        let (pad0, pad1, mipi0) = self.config.interface.pad_regs();
        self.write_reg(reg::PAD_OUTPUT_ENABLE0, pad0)?;
        self.write_reg(reg::PAD_OUTPUT_ENABLE1, pad1)?;
        self.write_reg(reg::MIPI_CTRL_00, mipi0)?;
        self.write_reg(reg::FORMAT_CTRL, self.config.format.format_code())?;

        self.write_u16_be(reg::TIMING_HS_HI, info.x_start)?;
        self.write_u16_be(reg::TIMING_VS_HI, info.y_start)?;
        self.write_u16_be(reg::TIMING_HW_HI, info.in_width)?;
        self.write_u16_be(reg::TIMING_VH_HI, info.in_height)?;
        self.write_u16_be(reg::TIMING_DVP_HS_HI, info.width)?;
        self.write_u16_be(reg::TIMING_DVP_VS_HI, info.height)?;
        self.write_u16_be(reg::TIMING_HTS_HI, info.hts)?;
        self.write_u16_be(reg::TIMING_VTS_HI, self.vts)?;

        self.write_reg(reg::AEC_PK_MANUAL, MANUAL_AEC_AGC)?;
        self.write_exposure_regs(self.exposure_lines)?;
        self.write_gain_regs(self.gain_reg)?;
        self.write_reg(reg::TIMING_TC_REG18, self.tc18_byte())?;
        self.write_reg(reg::ANA_ARRAY_01, self.ana_array_byte())?;
        self.write_reg(reg::PRE_ISP_TEST, TestPattern::Disabled.reg_code())?;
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
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_SW_RESET)?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)?;
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = 0;
        self.streaming = false;
        self.write_reg(reg::AEC_PK_MANUAL, MANUAL_AEC_AGC)?;
        self.write_reg(reg::TIMING_TC_REG18, self.tc18_byte())?;
        self.write_reg(reg::ANA_ARRAY_01, self.ana_array_byte())?;
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)?;
        self.configured = true;
        Ok(())
    }

    /// Exits software power-down and starts streaming (`SYS_CTRL0 = 0x02`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_STREAM)?;
        self.streaming = true;
        Ok(())
    }

    /// Enters software power-down standby (`SYS_CTRL0 = 0x42`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`, re-clamping
    /// exposure atomically via group hold (`0x3212`) when `VTS` shrinks.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        let prev_vts = self.vts;
        let prev_exp = self.exposure_lines;
        self.vts = clamped;
        let new_exp = self.clamped_exposure(self.exposure_lines);
        self.exposure_lines = new_exp;
        let res = self
            .write_reg(reg::GROUP_ACCESS, GROUP_START_0)
            .and_then(|()| self.write_u16_be(reg::TIMING_VTS_HI, clamped))
            .and_then(|()| self.write_exposure_regs(new_exp))
            .and_then(|()| self.write_reg(reg::GROUP_ACCESS, GROUP_END_0))
            .and_then(|()| self.write_reg(reg::GROUP_ACCESS, GROUP_LAUNCH_0));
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

    /// Sets manual exposure in whole lines (`0x3500..=0x3502`, packed as `lines << 4`).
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

    /// Sets 9-bit octave analog gain directly (`0x0000..=0x01FF`, `0x350A..=0x350B`).
    pub fn set_gain_reg(&mut self, reg_val: u16) -> Result<u16> {
        let clamped = reg_val & GAIN_REG_MAX;
        self.write_gain_regs(clamped)?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_ov_reg(gain_q8);
        self.set_gain_reg(code)?;
        Ok(ov_reg_to_gain_q8(code))
    }

    /// Atomically updates manual exposure lines and 9-bit gain via group hold (`0x3212`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_reg: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_reg & GAIN_REG_MAX;
        self.write_reg(reg::GROUP_ACCESS, GROUP_START_0)?;
        self.write_exposure_regs(exp)?;
        self.write_gain_regs(gain)?;
        self.write_reg(reg::GROUP_ACCESS, GROUP_END_0)?;
        self.write_reg(reg::GROUP_ACCESS, GROUP_LAUNCH_0)?;
        self.exposure_lines = exp;
        self.gain_reg = gain;
        Ok((exp, gain))
    }

    /// Enables or disables horizontal mirror (`TIMING_TC_REG18` bit 6 + `ANA_ARRAY_01`) with
    /// rollback on bus error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_reg(reg::TIMING_TC_REG18, self.tc18_byte())
            .and_then(|()| self.write_reg(reg::ANA_ARRAY_01, self.ana_array_byte()));
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`TIMING_TC_REG18` bit 5) with rollback on bus error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::TIMING_TC_REG18, self.tc18_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in test pattern generator (`PRE_ISP_TEST`, `0x503D`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::PRE_ISP_TEST, pattern.reg_code())?;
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
        let raw = u32::from(lines) << 4;
        self.write_reg(reg::EXPOSURE_HI, ((raw >> 16) & 0x0F) as u8)?;
        self.write_reg(reg::EXPOSURE_MID, ((raw >> 8) & 0xFF) as u8)?;
        self.write_reg(reg::EXPOSURE_LO, (raw & 0xFF) as u8)
    }

    fn write_gain_regs(&mut self, reg_val: u16) -> Result<()> {
        self.write_reg(reg::GAIN_HI, ((reg_val >> 8) & 0x01) as u8)?;
        self.write_reg(reg::GAIN_LO, (reg_val & 0xFF) as u8)
    }
}

impl<I: I2c> CameraControl for Ov2710<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ov2710::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov2710::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2710::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2710::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2710::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov2710::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov2710::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ov2710<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2710::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2710::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2710::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov2710<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov2710::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov2710::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov2710<I> {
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
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_SW_RESET)
            .await?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)
            .await?;

        let info = mode.info();
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_reg = 0;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        let (pad0, pad1, mipi0) = self.config.interface.pad_regs();
        self.write_reg_async(reg::PAD_OUTPUT_ENABLE0, pad0).await?;
        self.write_reg_async(reg::PAD_OUTPUT_ENABLE1, pad1).await?;
        self.write_reg_async(reg::MIPI_CTRL_00, mipi0).await?;
        self.write_reg_async(reg::FORMAT_CTRL, self.config.format.format_code())
            .await?;

        self.write_u16_be_async(reg::TIMING_HS_HI, info.x_start)
            .await?;
        self.write_u16_be_async(reg::TIMING_VS_HI, info.y_start)
            .await?;
        self.write_u16_be_async(reg::TIMING_HW_HI, info.in_width)
            .await?;
        self.write_u16_be_async(reg::TIMING_VH_HI, info.in_height)
            .await?;
        self.write_u16_be_async(reg::TIMING_DVP_HS_HI, info.width)
            .await?;
        self.write_u16_be_async(reg::TIMING_DVP_VS_HI, info.height)
            .await?;
        self.write_u16_be_async(reg::TIMING_HTS_HI, info.hts)
            .await?;
        self.write_u16_be_async(reg::TIMING_VTS_HI, self.vts)
            .await?;

        self.write_reg_async(reg::AEC_PK_MANUAL, MANUAL_AEC_AGC)
            .await?;
        self.write_exposure_regs_async(self.exposure_lines).await?;
        self.write_gain_regs_async(self.gain_reg).await?;
        self.write_reg_async(reg::TIMING_TC_REG18, self.tc18_byte())
            .await?;
        self.write_reg_async(reg::ANA_ARRAY_01, self.ana_array_byte())
            .await?;
        self.write_reg_async(reg::PRE_ISP_TEST, TestPattern::Disabled.reg_code())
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
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_SW_RESET)
            .await?;
        self.configured = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)
            .await?;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = 0;
        self.streaming = false;
        self.write_reg_async(reg::AEC_PK_MANUAL, MANUAL_AEC_AGC)
            .await?;
        self.write_reg_async(reg::TIMING_TC_REG18, self.tc18_byte())
            .await?;
        self.write_reg_async(reg::ANA_ARRAY_01, self.ana_array_byte())
            .await?;
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)
            .await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_STREAM)
            .await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SYS_CTRL0, SYS_CTRL0_STANDBY)
            .await?;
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
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_START_0)
                .await?;
            self.write_u16_be_async(reg::TIMING_VTS_HI, clamped).await?;
            self.write_exposure_regs_async(new_exp).await?;
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_END_0).await?;
            self.write_reg_async(reg::GROUP_ACCESS, GROUP_LAUNCH_0)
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

    /// Async twin of [`set_gain_reg`](Self::set_gain_reg).
    pub async fn set_gain_reg_async(&mut self, reg_val: u16) -> Result<u16> {
        let clamped = reg_val & GAIN_REG_MAX;
        self.write_gain_regs_async(clamped).await?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_ov_reg(gain_q8);
        self.set_gain_reg_async(code).await?;
        Ok(ov_reg_to_gain_q8(code))
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_reg: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_reg & GAIN_REG_MAX;
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_START_0)
            .await?;
        self.write_exposure_regs_async(exp).await?;
        self.write_gain_regs_async(gain).await?;
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_END_0).await?;
        self.write_reg_async(reg::GROUP_ACCESS, GROUP_LAUNCH_0)
            .await?;
        self.exposure_lines = exp;
        self.gain_reg = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = async {
            self.write_reg_async(reg::TIMING_TC_REG18, self.tc18_byte())
                .await?;
            self.write_reg_async(reg::ANA_ARRAY_01, self.ana_array_byte())
                .await
        }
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
            .write_reg_async(reg::TIMING_TC_REG18, self.tc18_byte())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::PRE_ISP_TEST, pattern.reg_code())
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
        let raw = u32::from(lines) << 4;
        self.write_reg_async(reg::EXPOSURE_HI, ((raw >> 16) & 0x0F) as u8)
            .await?;
        self.write_reg_async(reg::EXPOSURE_MID, ((raw >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(reg::EXPOSURE_LO, (raw & 0xFF) as u8)
            .await
    }

    async fn write_gain_regs_async(&mut self, reg_val: u16) -> Result<()> {
        self.write_reg_async(reg::GAIN_HI, ((reg_val >> 8) & 0x01) as u8)
            .await?;
        self.write_reg_async(reg::GAIN_LO, (reg_val & 0xFF) as u8)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov2710<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov2710::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov2710::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov2710::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov2710::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov2710::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2710::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov2710::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov2710<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2710::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2710::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2710::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov2710<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov2710::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov2710::set_vts_async(self, vts).await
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
    fn mode_fps_exposure_and_octave_gain_are_exact_integer() {
        let fhd = Mode::Fhd1920x1080Fps30.info();
        assert_eq!(fhd.width, ARRAY_WIDTH);
        assert_eq!(fhd.height, ARRAY_HEIGHT);
        assert_eq!(fhd.max_fps_x10(), 300);
        assert_eq!(fhd.vts_for_fps_x10(150), Some(2_222));
        assert_eq!(fhd.frame_rate_hz_x10(2_222), 150);
        assert_eq!(fhd.vts_for_fps_x10(0), None);
        // 200 lines @ 2400 / 80 MHz = 6_000 us exact
        assert_eq!(fhd.lines_to_exposure_us(200), 6_000);
        assert_eq!(fhd.exposure_us_to_lines(6_000), 200);

        let hd = Mode::Hd1280x720Fps60.info();
        assert_eq!(hd.max_fps_x10(), 600);
        assert_eq!(hd.vts_for_fps_x10(300), Some(1_667));
        assert_eq!(hd.frame_rate_hz_x10(1_667), 300);
        // 200 lines @ 1600 / 80 MHz = 4_000 us exact
        assert_eq!(hd.lines_to_exposure_us(200), 4_000);
        assert_eq!(hd.exposure_us_to_lines(4_000), 200);

        let vga = Mode::Vga640x480Fps120.info();
        assert_eq!(vga.max_fps_x10(), 1_200);
        assert_eq!(vga.vts_for_fps_x10(600), Some(1_042));
        assert_eq!(vga.frame_rate_hz_x10(1_042), 600);
        // 250 lines @ 1280 / 80 MHz = 4_000 us exact
        assert_eq!(vga.lines_to_exposure_us(250), 4_000);
        assert_eq!(vga.exposure_us_to_lines(4_000), 250);

        // 9-bit octave gain encoding
        assert_eq!(gain_q8_to_ov_reg(0), 0x0000);
        assert_eq!(gain_q8_to_ov_reg(256), 0x0000);
        assert_eq!(gain_q8_to_ov_reg(384), 0x0008);
        assert_eq!(gain_q8_to_ov_reg(512), 0x0010);
        assert_eq!(gain_q8_to_ov_reg(1_024), 0x0030);
        assert_eq!(gain_q8_to_ov_reg(4_096), 0x00F0);
        assert_eq!(gain_q8_to_ov_reg(8_192), 0x01F0);
        assert_eq!(gain_q8_to_ov_reg(u16::MAX), GAIN_REG_MAX);
        assert_eq!(ov_reg_to_gain_q8(0x0000), 256);
        assert_eq!(ov_reg_to_gain_q8(0x0008), 384);
        assert_eq!(ov_reg_to_gain_q8(0x0010), 512);
        assert_eq!(ov_reg_to_gain_q8(0x0030), 1_024);
        assert_eq!(ov_reg_to_gain_q8(0x00F0), 4_096);
        assert_eq!(ov_reg_to_gain_q8(0x01F0), 8_192);
        assert_eq!(ov_reg_to_gain_q8(GAIN_REG_MAX), 15_872);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes() {
        for mode in [
            Mode::Fhd1920x1080Fps30,
            Mode::Hd1280x720Fps60,
            Mode::Vga640x480Fps120,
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

            let guard_us = 1_000;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 60_000, guard_us);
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
