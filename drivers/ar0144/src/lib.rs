//! Generic, board-agnostic onsemi AR0144CS 1 MP (`1280x800`) monochrome / color global-shutter
//! MIPI-CSI CMOS image sensor driver over I2C (`0x10` / `0x18`, 16-bit big-endian register
//! addresses and 16-bit big-endian register values).
//!
//! Status: `untested on board`.
//!
//! Supports full-resolution `1280x800` @ 60 FPS, high-rate `1280x800` @ 120 FPS (2-lane 148.5 MHz
//! pixel clock), and 2x2-binned `640x400` @ 120 FPS modes, plus caller-supplied board-specific
//! PLL/PHY tables via [`Ar0144::init_with_table`]. All exposure, VTS, frame-rate, and coarse/fine
//! analog-gain conversions use pure 32-bit chunked integer arithmetic with zero floating-point
//! codegen, zero `__udivdi3`, and zero steady-state heap allocations. Implements [`CameraControl`]
//! and [`AsyncCameraControl`].
//!
//! Register addresses, 16-bit big-endian word layout, `CHIP_VERSION_REG` (`0x3000` = `0x0356`),
//! `RESET_REGISTER` (`0x301A`), `GROUPED_PARAMETER_HOLD` (`0x3022`), `READ_MODE` (`0x3040`),
//! `ANALOG_GAIN` (`0x3060` coarse/fine encoding), `TEST_PATTERN_MODE` (`0x3070`), `SERIAL_FORMAT`
//! (`0x31AE`), and `DATA_FORMAT_BITS` (`0x31AC`) are transcribed from the onsemi AR0144CS
//! Datasheet (AND9456 / AR0144CS-D) and Linux v6.12 `drivers/media/i2c/ar0144.c`.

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

/// Default 7-bit I2C address (`SADDR` low; 8-bit `0x20`/`0x21`).
pub const DEFAULT_ADDRESS: u8 = 0x10;
/// Alternate 7-bit I2C address (`SADDR` high; 8-bit `0x30`/`0x31`).
pub const ALT_ADDRESS: u8 = 0x18;

/// Expected 16-bit `CHIP_VERSION_REG` (`0x3000`) value for AR0144CS silicon.
pub const CHIP_ID: u16 = 0x0356;

/// Full pixel array width (1280).
pub const ARRAY_WIDTH: u16 = 1280;
/// Full pixel array height (800).
pub const ARRAY_HEIGHT: u16 = 800;

/// Standard 60 FPS pixel rate in Hz (`74.25 MHz = 16 * 15_625 * 297`).
pub const PIXEL_RATE_60FPS_HZ: u32 = 74_250_000;
/// High-rate 120 FPS pixel rate in Hz (`148.5 MHz = 32 * 15_625 * 297`).
pub const PIXEL_RATE_120FPS_HZ: u32 = 148_500_000;
/// Minimum line length (`LINE_LENGTH_PCK` `0x300C`, Linux `ar0144.c`: `1488`).
pub const DEFAULT_HTS: u16 = 1_488;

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

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 20;

/// onsemi AR0144CS 16-bit register map (16-bit BE values; Linux v6.12 `ar0144.c`).
pub mod reg {
    /// Chip version / model ID (`0x0356`).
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
    /// Read mode (`bit 15` vflip, `bit 14` hflip, bits `[13:10]` X/Y binning).
    pub const READ_MODE: u16 = 0x3040;
    /// Digital global gain (`0x0080` = `1.0x`).
    pub const GLOBAL_GAIN: u16 = 0x305E;
    /// Coarse/fine analog gain (`bits [6:4]` coarse `0..=4`, `bits [3:0]` fine `0..=15`).
    pub const ANALOG_GAIN: u16 = 0x3060;
    /// Test pattern select (`0` off, `1` solid, `2` color bars, `3` fade bars, `256` walking 1s).
    pub const TEST_PATTERN_MODE: u16 = 0x3070;
    /// Horizontal odd pixel increment (`0x0001` full, `0x0003` 2x subsampling).
    pub const X_ODD_INC: u16 = 0x30A2;
    /// Vertical odd pixel increment (`0x0001` full, `0x0003` 2x subsampling).
    pub const Y_ODD_INC: u16 = 0x30A6;
    /// Data format bits (`0x0C0C` RAW12, `0x0A0A` RAW10, `0x0808` RAW8).
    pub const DATA_FORMAT_BITS: u16 = 0x31AC;
    /// Serial interface format (`0x0202` 2-lane MIPI, `0x0201` 1-lane MIPI).
    pub const SERIAL_FORMAT: u16 = 0x31AE;

    /// `RESET_REGISTER` bit 0: assert software reset.
    pub const RESET_BIT: u16 = 1 << 0;
    /// `RESET_REGISTER` bit 2: streaming enable.
    pub const STREAM_BIT: u16 = 1 << 2;
    /// `RESET_REGISTER` bit 8: enable GPI input pins (including external `TRIGGER`).
    pub const RESET_GPI_EN: u16 = 1 << 8;
    /// `RESET_REGISTER` bit 11: keep PLL locked during standby for immediate trigger response.
    pub const RESET_FORCED_PLL_ON: u16 = 1 << 11;
    /// Standard `RESET_REGISTER` standby base (`RESTART_BAD | MASK_BAD | LOCK_REG`).
    pub const RESET_STANDBY_BASE: u16 = 0x0058;
    /// `READ_MODE` bit 15: vertical flip.
    pub const READ_MODE_VFLIP: u16 = 1 << 15;
    /// `READ_MODE` bit 14: horizontal mirror.
    pub const READ_MODE_HFLIP: u16 = 1 << 14;
    /// `READ_MODE` 2x2 digital binning bits (`Y_BIN_EN | X_BIN_EN`).
    pub const READ_MODE_BIN2X2: u16 = 0x2800;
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

/// Pixel bit depth (`reg::DATA_FORMAT_BITS`, `0x31AC`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum PixelDepth {
    /// 8-bit raw (`0x0808`).
    Raw8 = 0x0808,
    /// 10-bit raw (`0x0A0A`).
    Raw10 = 0x0A0A,
    /// 12-bit raw (`0x0C0C`, native ADC depth).
    #[default]
    Raw12 = 0x0C0C,
}

/// Built-in global-shutter AR0144 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1280x800` @ 60.1 FPS (`74.25 MHz` pixel rate, `HTS = 1488`, `VTS = 830`).
    #[default]
    Full1280x800Fps60,
    /// Full-array `1280x800` @ 120.2 FPS (`148.5 MHz` pixel rate, `HTS = 1488`, `VTS = 830`).
    Full1280x800Fps120,
    /// 2x2-binned `640x400` @ 120.2 FPS (`74.25 MHz` pixel rate, `HTS = 1488`, `VTS = 415`).
    Binned640x400Fps120,
}

impl Mode {
    /// Returns the mode's timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1280x800Fps60 => ModeInfo {
                width: 1280,
                height: 800,
                hts: DEFAULT_HTS,
                default_vts: 830,
                min_vts: 830,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
                read_mode_base: 0x0000,
                odd_inc: 0x0001,
            },
            Self::Full1280x800Fps120 => ModeInfo {
                width: 1280,
                height: 800,
                hts: DEFAULT_HTS,
                default_vts: 830,
                min_vts: 830,
                pixel_rate_hz: PIXEL_RATE_120FPS_HZ,
                read_mode_base: 0x0000,
                odd_inc: 0x0001,
            },
            Self::Binned640x400Fps120 => ModeInfo {
                width: 640,
                height: 400,
                hts: DEFAULT_HTS,
                default_vts: 415,
                min_vts: 415,
                pixel_rate_hz: PIXEL_RATE_60FPS_HZ,
                read_mode_base: reg::READ_MODE_BIN2X2,
                odd_inc: 0x0003,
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
    /// Horizontal total size (`LINE_LENGTH_PCK`) in pixel clocks.
    pub hts: u16,
    /// Default vertical total size (`FRAME_LENGTH_LINES`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// Base `READ_MODE` (`0x3040`) value without flip bits.
    pub read_mode_base: u16,
    /// `X_ODD_INC`/`Y_ODD_INC` value (`0x0001` full, `0x0003` 2x binning).
    pub odd_inc: u16,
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_60FPS_HZ {
            // 74_250_000 = 16 * 15_625 * 297
            div_u64_by_u16(div_u64_by_u16(rounded >> 4, 15_625), 297)
        } else if self.pixel_rate_hz == PIXEL_RATE_120FPS_HZ {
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

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `601` = `60.1 fps`) for `vts`.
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
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the AR0144 `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 4, EXPOSURE_MIN)` and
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
    let m60 = Mode::Full1280x800Fps60.info();
    let m120 = Mode::Full1280x800Fps120.info();
    let binned = Mode::Binned640x400Fps120.info();
    assert!(m60.frame_period_us(m60.default_vts) > 16_000);
    assert!(
        m60.max_exposure_us(m60.default_vts, 500) <= m60.frame_period_us(m60.default_vts) - 500
    );
    assert!(
        m60.budget_capped_exposure_lines(m60.default_vts, u32::MAX, 0)
            <= m60.default_vts - EXPOSURE_MARGIN
    );
    assert!(m120.frame_period_us(m120.default_vts) > 8_000);
    assert!(
        m120.max_exposure_us(m120.default_vts, 500) <= m120.frame_period_us(m120.default_vts) - 500
    );
    assert!(binned.frame_period_us(binned.default_vts) > 8_000);
    assert!(
        binned.max_exposure_us(binned.default_vts, 500)
            <= binned.frame_period_us(binned.default_vts) - 500
    );
};

/// Frame capture trigger mode (`reg::RESET_REGISTER`, `0x301A`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// Free-running continuous readout controlled by [`Ar0144::stream_on`] / [`Ar0144::stream_off`].
    #[default]
    FreeRun,
    /// Hardware external-trigger standby (`GPI_EN | FORCED_PLL_ON`, `STREAM_BIT = 0`).
    ///
    /// A rising edge on the sensor `TRIGGER` pin captures one global-shutter frame.
    ExternalTrigger,
}

/// Built-in test patterns (`reg::TEST_PATTERN_MODE`, `0x3070`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled = 0,
    /// Solid constant gray value.
    SolidColor = 1,
    /// 100% full color/grayscale bars.
    ColorBars = 2,
    /// Fade-to-gray color bars.
    FadeToGrayBars = 3,
    /// Walking 1s bit test pattern.
    WalkingOnes = 256,
}

/// Static sensor hardware configuration for [`Ar0144::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x10` or `0x18`).
    pub address: u8,
    /// Raw pixel bit depth (`Raw8`, `Raw10`, `Raw12`).
    pub depth: PixelDepth,
    /// Number of MIPI CSI-2 data lanes (`1` or `2`, default `2`).
    pub mipi_lanes: u8,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            depth: PixelDepth::Raw12,
            mipi_lanes: 2,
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
            depth: PixelDepth::Raw12,
            mipi_lanes: 2,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets pixel depth and MIPI lane count (`1` or `2`).
    pub const fn with_link(mut self, depth: PixelDepth, mipi_lanes: u8) -> Self {
        self.depth = depth;
        self.mipi_lanes = mipi_lanes;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 gain multiplier (`256` = `1.0x`, `512` = `2.0x`, `4096` = `16.0x`) into an
/// onsemi AR0144 `ANALOG_GAIN` (`0x3060`) register word `(coarse << 4) | fine`, where
/// `gain = 2^coarse * (1 + fine / 16)` (`0x0000..=0x0040`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u16 {
    if gain_q8 <= 256 {
        return AGAIN_MIN;
    }
    if gain_q8 >= 4_096 {
        return AGAIN_MAX;
    }
    let mut coarse: u16 = 0;
    let mut base: u32 = 256;
    while coarse < 3 && (base << 1) <= (gain_q8 as u32) {
        coarse += 1;
        base <<= 1;
    }
    // Fine step in 0..=15: gain = base * (16 + fine) / 16 -> fine = round((gain - base) * 16 / base)
    let rem = (gain_q8 as u32) - base;
    let fine = ((rem * 16) + (base >> 1)) / base;
    if fine >= 16 {
        (coarse + 1) << 4
    } else {
        (coarse << 4) | (fine as u16)
    }
}

/// Converts an AR0144 `ANALOG_GAIN` (`0x3060`) code back into a Q8.8 multiplier (`256` = `1.0x`).
pub const fn gain_code_to_q8(code: u16) -> u16 {
    let coarse = (code >> 4) & 0x07;
    let fine = code & 0x0F;
    if coarse >= 4 {
        return 4_096;
    }
    let base = 256u32 << coarse;
    (base + ((base * (fine as u32)) >> 4)) as u16
}

/// Generic onsemi AR0144CS global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Ar0144<I> {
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
    trigger_mode: TriggerMode,
    test_pattern: TestPattern,
}

impl<I> Ar0144<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or `mipi_lanes`
    /// is not `1` or `2`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address)
            || (config.mipi_lanes != 1 && config.mipi_lanes != 2)
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1280x800Fps60.info();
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
            trigger_mode: TriggerMode::FreeRun,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x10`, 2-lane MIPI RAW12).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1280x800Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                depth: PixelDepth::Raw12,
                mipi_lanes: 2,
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
            trigger_mode: TriggerMode::FreeRun,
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

    /// Returns the current `FRAME_LENGTH_LINES` (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current `COARSE_INTEGRATION_TIME` in whole lines.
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

    /// Returns the current `ANALOG_GAIN` (`0x3060`) register word.
    pub const fn gain_code(&self) -> u16 {
        self.gain_code
    }

    /// Returns whether MIPI streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active [`TriggerMode`].
    pub const fn trigger_mode(&self) -> TriggerMode {
        self.trigger_mode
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

    fn read_mode_value(&self) -> u16 {
        let mut val = self.mode.read_mode_base;
        if self.hflip {
            val |= reg::READ_MODE_HFLIP;
        }
        if self.vflip {
            val |= reg::READ_MODE_VFLIP;
        }
        val
    }

    const fn serial_format_word(&self) -> u16 {
        0x0200 | (self.config.mipi_lanes as u16)
    }
}

impl<I> SensorTimingInfo for Ar0144<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_60FPS_HZ => (24_000_000, 99, 2, 16),
            PIXEL_RATE_120FPS_HZ => (24_000_000, 99, 2, 8),
            rate => (rate, 1, 1, 1),
        };
        let bpp = match self.config.depth {
            PixelDepth::Raw8 => 8,
            PixelDepth::Raw10 => 10,
            PixelDepth::Raw12 => 12,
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
            lanes: self.config.mipi_lanes,
        }
    }
}

impl<I: I2c> Ar0144<I> {
    /// Reads the 16-bit `CHIP_VERSION` register (`0x3000`).
    pub fn chip_id(&mut self) -> Result<u16> {
        self.read_u16(reg::CHIP_VERSION)
    }

    /// Verifies [`CHIP_ID`] (`0x0356`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Asserts software reset (`RESET_REGISTER = 0x0001`) and waits 20 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_u16(reg::RESET_REGISTER, reg::RESET_BIT)?;
        self.configured = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::FreeRun;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures MIPI link format, window coordinates, HTS/VTS, binning,
    /// flips, default gain/exposure, and leaves the sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info();
        self.write_u16(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)?;
        self.write_u16(reg::SERIAL_FORMAT, self.serial_format_word())?;
        self.write_u16(reg::DATA_FORMAT_BITS, self.config.depth as u16)?;
        self.write_u16(reg::X_ADDR_START, 0)?;
        self.write_u16(reg::Y_ADDR_START, 0)?;
        self.write_u16(reg::X_ADDR_END, ARRAY_WIDTH - 1)?;
        self.write_u16(reg::Y_ADDR_END, ARRAY_HEIGHT - 1)?;
        self.write_u16(reg::X_ODD_INC, info.odd_inc)?;
        self.write_u16(reg::Y_ODD_INC, info.odd_inc)?;
        self.write_u16(reg::LINE_LENGTH_PCK, info.hts)?;
        self.write_u16(reg::FRAME_LENGTH_LINES, info.default_vts)?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_code = AGAIN_MIN;
        self.write_u16(reg::COARSE_INTEGRATION_TIME, self.exposure_lines)?;
        self.write_u16(reg::ANALOG_GAIN, self.gain_code)?;
        self.write_u16(reg::GLOBAL_GAIN, 0x0080)?;
        self.write_u16(reg::READ_MODE, self.read_mode_value())?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied 16-bit register table verbatim, applies
    /// `mode` metadata & flips, and leaves the sensor in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal16],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.write_u16(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.write_u16(reg::READ_MODE, self.read_mode_value())?;
        self.write_u16(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Starts MIPI-CSI free-running streaming (`RESET_REGISTER = RESET_STANDBY_BASE | STREAM_BIT`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_u16(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::STREAM_BIT,
        )?;
        self.streaming = true;
        self.trigger_mode = TriggerMode::FreeRun;
        Ok(())
    }

    /// Stops MIPI-CSI streaming and enters standby (`RESET_REGISTER = RESET_STANDBY_BASE`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_u16(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)?;
        self.streaming = false;
        self.trigger_mode = TriggerMode::FreeRun;
        Ok(())
    }

    /// Selects free-run vs external hardware trigger mode (`RESET_REGISTER`, `0x301A`).
    ///
    /// [`TriggerMode::ExternalTrigger`] sets `GPI_EN | FORCED_PLL_ON` with `STREAM_BIT` cleared so
    /// the sensor waits in PLL-locked standby for a rising edge on the `TRIGGER` pin.
    /// [`TriggerMode::FreeRun`] clears `GPI_EN | FORCED_PLL_ON` and returns to standby.
    pub fn set_trigger_mode(&mut self, mode: TriggerMode) -> Result<()> {
        let word = match mode {
            TriggerMode::FreeRun => reg::RESET_STANDBY_BASE,
            TriggerMode::ExternalTrigger => {
                reg::RESET_STANDBY_BASE | reg::RESET_GPI_EN | reg::RESET_FORCED_PLL_ON
            }
        };
        self.write_u16(reg::RESET_REGISTER, word)?;
        self.streaming = false;
        self.trigger_mode = mode;
        Ok(())
    }

    /// Sets vertical total size (`FRAME_LENGTH_LINES`), clamped to `[mode.min_vts, VTS_MAX]`.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16(reg::FRAME_LENGTH_LINES, clamped)?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_u16(reg::COARSE_INTEGRATION_TIME, exp)?;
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

    /// Sets `COARSE_INTEGRATION_TIME` in whole lines, clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_u16(reg::COARSE_INTEGRATION_TIME, clamped)?;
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

    /// Sets raw `ANALOG_GAIN` (`0x3060`) register word, clamped to `[AGAIN_MIN, AGAIN_MAX]`.
    pub fn set_gain_code(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16(reg::ANALOG_GAIN, clamped)?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning the register word written.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code(gain_q8_to_code(gain_q8))
    }

    /// Atomically updates exposure and analog gain using `GROUPED_PARAMETER_HOLD` (`0x3022`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_code: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16(reg::GROUPED_PARAMETER_HOLD, 0x0001)?;
        self.write_u16(reg::COARSE_INTEGRATION_TIME, exp)?;
        self.write_u16(reg::ANALOG_GAIN, gain)?;
        self.write_u16(reg::GROUPED_PARAMETER_HOLD, 0x0000)?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Sets horizontal mirror (`READ_MODE` bit 14).
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_u16(reg::READ_MODE, self.read_mode_value())
    }

    /// Sets vertical flip (`READ_MODE` bit 15).
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_u16(reg::READ_MODE, self.read_mode_value())
    }

    /// Configures the built-in test pattern (`TEST_PATTERN_MODE`, `0x3070`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16(reg::TEST_PATTERN_MODE, pattern as u16)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 16-bit big-endian register value.
    pub fn read_u16(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Writes one 16-bit big-endian register value.
    pub fn write_u16(&mut self, register: u16, value: u16) -> Result<()> {
        let [r_hi, r_lo] = register.to_be_bytes();
        let [v_hi, v_lo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[r_hi, r_lo, v_hi, v_lo])
            .map_err(i2c_status)
    }
}

impl<I: I2c> CameraControl for Ar0144<I> {
    fn stream_on(&mut self) -> Result<()> {
        Ar0144::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ar0144::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ar0144::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ar0144::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ar0144::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ar0144::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ar0144::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Ar0144<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ar0144::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ar0144::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ar0144::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ar0144<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ar0144::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ar0144::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ar0144<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        self.read_u16_async(reg::CHIP_VERSION).await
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
        self.write_u16_async(reg::RESET_REGISTER, reg::RESET_BIT)
            .await?;
        self.configured = false;
        self.streaming = false;
        self.trigger_mode = TriggerMode::FreeRun;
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
        let info = mode.info();
        self.write_u16_async(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)
            .await?;
        self.write_u16_async(reg::SERIAL_FORMAT, self.serial_format_word())
            .await?;
        self.write_u16_async(reg::DATA_FORMAT_BITS, self.config.depth as u16)
            .await?;
        self.write_u16_async(reg::X_ADDR_START, 0).await?;
        self.write_u16_async(reg::Y_ADDR_START, 0).await?;
        self.write_u16_async(reg::X_ADDR_END, ARRAY_WIDTH - 1)
            .await?;
        self.write_u16_async(reg::Y_ADDR_END, ARRAY_HEIGHT - 1)
            .await?;
        self.write_u16_async(reg::X_ODD_INC, info.odd_inc).await?;
        self.write_u16_async(reg::Y_ODD_INC, info.odd_inc).await?;
        self.write_u16_async(reg::LINE_LENGTH_PCK, info.hts).await?;
        self.write_u16_async(reg::FRAME_LENGTH_LINES, info.default_vts)
            .await?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_code = AGAIN_MIN;
        self.write_u16_async(reg::COARSE_INTEGRATION_TIME, self.exposure_lines)
            .await?;
        self.write_u16_async(reg::ANALOG_GAIN, self.gain_code)
            .await?;
        self.write_u16_async(reg::GLOBAL_GAIN, 0x0080).await?;
        self.write_u16_async(reg::READ_MODE, self.read_mode_value())
            .await?;
        self.configured = true;
        self.streaming = false;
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
        for entry in table {
            self.write_u16_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.write_u16_async(reg::READ_MODE, self.read_mode_value())
            .await?;
        self.write_u16_async(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)
            .await?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_u16_async(
            reg::RESET_REGISTER,
            reg::RESET_STANDBY_BASE | reg::STREAM_BIT,
        )
        .await?;
        self.streaming = true;
        self.trigger_mode = TriggerMode::FreeRun;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_u16_async(reg::RESET_REGISTER, reg::RESET_STANDBY_BASE)
            .await?;
        self.streaming = false;
        self.trigger_mode = TriggerMode::FreeRun;
        Ok(())
    }

    /// Async twin of [`set_trigger_mode`](Self::set_trigger_mode).
    pub async fn set_trigger_mode_async(&mut self, mode: TriggerMode) -> Result<()> {
        let word = match mode {
            TriggerMode::FreeRun => reg::RESET_STANDBY_BASE,
            TriggerMode::ExternalTrigger => {
                reg::RESET_STANDBY_BASE | reg::RESET_GPI_EN | reg::RESET_FORCED_PLL_ON
            }
        };
        self.write_u16_async(reg::RESET_REGISTER, word).await?;
        self.streaming = false;
        self.trigger_mode = mode;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_async(reg::FRAME_LENGTH_LINES, clamped)
            .await?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_u16_async(reg::COARSE_INTEGRATION_TIME, exp)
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
        self.write_u16_async(reg::COARSE_INTEGRATION_TIME, clamped)
            .await?;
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
        self.write_u16_async(reg::ANALOG_GAIN, clamped).await?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code_async(gain_q8_to_code(gain_q8)).await
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        gain_code: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16_async(reg::GROUPED_PARAMETER_HOLD, 0x0001)
            .await?;
        self.write_u16_async(reg::COARSE_INTEGRATION_TIME, exp)
            .await?;
        self.write_u16_async(reg::ANALOG_GAIN, gain).await?;
        self.write_u16_async(reg::GROUPED_PARAMETER_HOLD, 0x0000)
            .await?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_u16_async(reg::READ_MODE, self.read_mode_value())
            .await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_u16_async(reg::READ_MODE, self.read_mode_value())
            .await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16_async(reg::TEST_PATTERN_MODE, pattern as u16)
            .await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_u16`](Self::read_u16).
    pub async fn read_u16_async(&mut self, register: u16) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.bus
            .write_read(self.config.address, &register.to_be_bytes(), &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(u16::from_be_bytes(buf))
    }

    /// Async twin of [`write_u16`](Self::write_u16).
    pub async fn write_u16_async(&mut self, register: u16, value: u16) -> Result<()> {
        let [r_hi, r_lo] = register.to_be_bytes();
        let [v_hi, v_lo] = value.to_be_bytes();
        self.bus
            .write(self.config.address, &[r_hi, r_lo, v_hi, v_lo])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ar0144<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ar0144::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ar0144::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ar0144::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ar0144::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ar0144::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ar0144::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ar0144::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ar0144<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ar0144::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ar0144::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ar0144::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ar0144<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode.min_vts, VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ar0144::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ar0144::set_vts_async(self, vts).await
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
    fn mode_fps_exposure_and_coarse_fine_gain_are_exact_integer() {
        let m60 = Mode::Full1280x800Fps60.info();
        // 74_250_000 / (1488 * 830) = 60.119... -> 601 (60.1 fps)
        assert_eq!(m60.max_fps_x10(), 601);
        assert_eq!(m60.vts_for_fps_x10(300), Some(1_663));
        assert_eq!(m60.frame_rate_hz_x10(1_663), 300);
        assert_eq!(m60.vts_for_fps_x10(0), None);

        let m120 = Mode::Full1280x800Fps120.info();
        assert_eq!(m120.max_fps_x10(), 1_202);

        let binned = Mode::Binned640x400Fps120.info();
        assert_eq!(binned.max_fps_x10(), 1_202);

        // Exposure: 100 lines @ 1488 / 74.25 MHz = 2004.04 us -> 2004 us
        assert_eq!(m60.lines_to_exposure_us(100), 2_004);
        assert_eq!(m60.exposure_us_to_lines(2_004), 100);

        // Coarse/fine analog gain round-trip
        assert_eq!(gain_q8_to_code(256), 0x0000); // 1.0x
        assert_eq!(gain_q8_to_code(384), 0x0008); // 1.5x (coarse 0, fine 8)
        assert_eq!(gain_q8_to_code(512), 0x0010); // 2.0x (coarse 1, fine 0)
        assert_eq!(gain_q8_to_code(768), 0x0018); // 3.0x (coarse 1, fine 8)
        assert_eq!(gain_q8_to_code(1_024), 0x0020); // 4.0x
        assert_eq!(gain_q8_to_code(2_048), 0x0030); // 8.0x
        assert_eq!(gain_q8_to_code(4_096), 0x0040); // 16.0x
        assert_eq!(gain_code_to_q8(0x0018), 768);
        assert_eq!(gain_code_to_q8(0x0040), 4_096);
    }

    #[test]
    fn budget_capped_exposure_respects_guard_and_hw_margin() {
        for mode in [
            Mode::Full1280x800Fps60,
            Mode::Full1280x800Fps120,
            Mode::Binned640x400Fps120,
        ] {
            let info = mode.info();
            let frame_us = info.frame_period_us(info.default_vts);
            assert!(frame_us > 8_000);

            let max_us = info.max_exposure_us(info.default_vts, 500);
            assert!(max_us <= frame_us - 500);
            assert!(max_us >= frame_us - 600);

            let lines_no_guard = info.budget_capped_exposure_lines(info.default_vts, u32::MAX, 0);
            assert_eq!(lines_no_guard, info.default_vts - EXPOSURE_MARGIN);

            let lines_guarded = info.budget_capped_exposure_lines(info.default_vts, u32::MAX, 800);
            assert!(info.lines_to_exposure_us(lines_guarded) <= frame_us - 800);

            assert_eq!(
                info.budget_capped_exposure_lines(info.default_vts, 5_000, frame_us + 200),
                EXPOSURE_MIN
            );
            let small = info.budget_capped_exposure_lines(info.default_vts, 2_000, 500);
            assert_eq!(small, info.exposure_us_to_lines(2_000));
        }
    }
}
