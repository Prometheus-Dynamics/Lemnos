//! Generic, board-agnostic Sony IMX519 16 MP (`4656x3496`) 2-lane MIPI-CSI CMOS image sensor
//! driver over I2C (`0x1A`, 16-bit big-endian register addresses and big-endian multi-byte
//! register fields).
//!
//! Status: `untested on board`.
//!
//! Supports full-resolution `4656x3496 @ 9 FPS` (`Full4656x3496Fps9`), 2x2-binned `2328x1748 @
//! 30 FPS` (`Binned2328x1748Fps30`), `1920x1080 @ 60 FPS` (`Hd1920x1080Fps60`), and `1280x720 @
//! 120 FPS` (`Hd1280x720Fps120`) modes on 2-lane MIPI-CSI RAW10, plus caller-supplied board
//! register tables via [`Imx519::init_with_table`]. All exposure, `FRAME_LENGTH_LINES` (`FLL`),
//! frame-rate, and Sony 10-bit analog + Q8.8 digital gain conversions use pure 32-bit chunked
//! integer arithmetic with zero floating-point codegen, zero `__udivdi3`, and zero steady-state
//! heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses (`0x0016..=0x0017`, `0x0100..=0x0104`, `0x0114`, `0x0202..=0x0205`,
//! `0x020E..=0x020F`, `0x0340..=0x034F`, `0x0600..=0x0601`, `0x0900..=0x0901`), chip ID
//! (`0x0519`), `EXPOSURE_OFFSET = 32`, `EXPOSURE_MIN = 4`, Sony analog gain formula
//! `gain = 1024 / (1024 - code)` (`0..=960`), digital gain (`0x0100..=0x0FFF`), orientation bits,
//! and test pattern codes are transcribed from Linux mainline `drivers/media/i2c/imx519.c` and
//! the Sony IMX519 datasheet.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the Sony IMX519 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x0016` = `0x05`, `CHIP_ID_LO` `0x0017` = `0x19`).
pub const CHIP_ID: u16 = 0x0519;

/// Full active pixel array width (4656).
pub const ARRAY_WIDTH: u16 = 4_656;
/// Full active pixel array height (3496).
pub const ARRAY_HEIGHT: u16 = 3_496;

/// Nominal 2-lane MIPI-CSI RAW10 pixel clock in Hz (`400 MHz`).
pub const PIXEL_RATE_HZ: u32 = 400_000_000;

/// Maximum 16-bit vertical frame length (`FRAME_LENGTH_LINES`, `0x0340..=0x0341`).
pub const FLL_MAX: u16 = 0xFFFF;
/// Minimum coarse integration time in whole lines (Linux `imx519.c`: `4`).
pub const EXPOSURE_MIN: u16 = 4;
/// Required margin between `FRAME_LENGTH_LINES` and `COARSE_INTEGRATION_TIME` (`32`).
pub const EXPOSURE_MARGIN: u16 = 32;

/// Minimum Sony 10-bit analog gain register code (`0` = `1.0x`).
pub const AGAIN_MIN: u16 = 0;
/// Maximum Sony 10-bit analog gain register code (`960` = `16.0x`, Linux `imx519.c`).
pub const AGAIN_MAX: u16 = 960;

/// Minimum Q8.8 digital gain register code (`0x0100` = `1.0x`).
pub const DGAIN_MIN: u16 = 0x0100;
/// Maximum Q8.8 digital gain register code (`0x0FFF` = `15.996x`).
pub const DGAIN_MAX: u16 = 0x0FFF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 5;

/// Sony IMX519 16-bit register map (big-endian register addresses and values; Linux `imx519.c`).
pub mod reg {
    /// Chip ID high byte (`0x05`).
    pub const CHIP_ID_HI: u16 = 0x0016;
    /// Chip ID low byte (`0x19`).
    pub const CHIP_ID_LO: u16 = 0x0017;
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Image orientation (`bit 0` = horizontal mirror, `bit 1` = vertical flip).
    pub const IMAGE_ORIENTATION: u16 = 0x0101;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Grouped parameter hold (`0x01` = hold, `0x00` = release/apply).
    pub const GROUPED_PARAMETER_HOLD: u16 = 0x0104;
    /// CSI lane mode (`0x01` = 2-lane MIPI-CSI).
    pub const CSI_LANE_MODE: u16 = 0x0114;
    /// Coarse integration time (`CIT`) 16-bit BE (`0x0202..=0x0203`).
    pub const COARSE_INTEGRATION_TIME_HI: u16 = 0x0202;
    /// Global analog gain 16-bit BE (`0..=960`, `0x0204..=0x0205`).
    pub const ANA_GAIN_GLOBAL_HI: u16 = 0x0204;
    /// Global digital gain 16-bit BE (`0x0100..=0x0FFF`, `0x020E..=0x020F`).
    pub const DIG_GAIN_GLOBAL_HI: u16 = 0x020E;
    /// Frame length lines (`FLL`) 16-bit BE (`0x0340..=0x0341`).
    pub const FRAME_LENGTH_LINES_HI: u16 = 0x0340;
    /// Line length pixel clocks (`LLP`) 16-bit BE (`0x0342..=0x0343`).
    pub const LINE_LENGTH_PCK_HI: u16 = 0x0342;
    /// Readout X start 16-bit BE.
    pub const X_ADD_STA_HI: u16 = 0x0344;
    /// Readout Y start 16-bit BE.
    pub const Y_ADD_STA_HI: u16 = 0x0346;
    /// Readout X end 16-bit BE.
    pub const X_ADD_END_HI: u16 = 0x0348;
    /// Readout Y end 16-bit BE.
    pub const Y_ADD_END_HI: u16 = 0x034A;
    /// Active output width 16-bit BE.
    pub const X_OUT_SIZE_HI: u16 = 0x034C;
    /// Active output height 16-bit BE.
    pub const Y_OUT_SIZE_HI: u16 = 0x034E;
    /// Test pattern select 16-bit BE (`0x0600..=0x0601`).
    pub const TEST_PATTERN_HI: u16 = 0x0600;
    /// Binning enable (`0x00` off, `0x01` on).
    pub const BINNING_MODE: u16 = 0x0900;
    /// Binning factor (`0x11` 1x1, `0x22` 2x2).
    pub const BINNING_TYPE: u16 = 0x0901;

    /// `IMAGE_ORIENTATION` bit 0: horizontal mirror.
    pub const ORIENT_HFLIP: u8 = 0x01;
    /// `IMAGE_ORIENTATION` bit 1: vertical flip.
    pub const ORIENT_VFLIP: u8 = 0x02;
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

/// Built-in Sony IMX519 2-lane MIPI-CSI RAW10 operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 16 MP `4656 x 3496` @ 9.0 FPS (`LLP = 12650`, `FLL = 3528`).
    #[default]
    Full4656x3496Fps9,
    /// 2x2-binned `2328 x 1748` @ 30.0 FPS (`LLP = 7500`, `FLL = 1780`).
    Binned2328x1748Fps30,
    /// Full HD `1920 x 1080` @ 60.0 FPS (`LLP = 5000`, `FLL = 1334`).
    Hd1920x1080Fps60,
    /// HD `1280 x 720` @ 120.0 FPS (`LLP = 4000`, `FLL = 833`).
    Hd1280x720Fps120,
}

impl Mode {
    /// Returns the mode's readout window, binning, and timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full4656x3496Fps9 => ModeInfo {
                width: 4_656,
                height: 3_496,
                x_start: 0,
                y_start: 0,
                x_end: 4_655,
                y_end: 3_495,
                llp: 12_650,
                default_fll: 3_528,
                min_fll: 3_528,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_mode: 0x00,
                binning_type: 0x11,
            },
            Self::Binned2328x1748Fps30 => ModeInfo {
                width: 2_328,
                height: 1_748,
                x_start: 0,
                y_start: 0,
                x_end: 4_655,
                y_end: 3_495,
                llp: 7_500,
                default_fll: 1_780,
                min_fll: 1_780,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_mode: 0x01,
                binning_type: 0x22,
            },
            Self::Hd1920x1080Fps60 => ModeInfo {
                width: 1_920,
                height: 1_080,
                x_start: 408,
                y_start: 668,
                x_end: 4_247,
                y_end: 2_827,
                llp: 5_000,
                default_fll: 1_334,
                min_fll: 1_112,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_mode: 0x01,
                binning_type: 0x22,
            },
            Self::Hd1280x720Fps120 => ModeInfo {
                width: 1_280,
                height: 720,
                x_start: 1_048,
                y_start: 1_028,
                x_end: 3_607,
                y_end: 2_467,
                llp: 4_000,
                default_fll: 833,
                min_fll: 752,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binning_mode: 0x01,
                binning_type: 0x22,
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
    /// Readout `X_ADD_STA`.
    pub x_start: u16,
    /// Readout `Y_ADD_STA`.
    pub y_start: u16,
    /// Readout `X_ADD_END`.
    pub x_end: u16,
    /// Readout `Y_ADD_END`.
    pub y_end: u16,
    /// Horizontal line length (`LINE_LENGTH_PCK`, `LLP`).
    pub llp: u16,
    /// Default frame length (`FRAME_LENGTH_LINES`, `FLL`).
    pub default_fll: u16,
    /// Minimum safe `FLL` in lines.
    pub min_fll: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// `BINNING_MODE` (`0x00` off, `0x01` on).
    pub binning_mode: u8,
    /// `BINNING_TYPE` (`0x11` 1x1, `0x22` 2x2).
    pub binning_type: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, FLL_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.llp == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_HZ {
            let num = (exposure_us as u64) * 400u64;
            div_u64_by_u16(num.saturating_add((self.llp as u64) / 2), self.llp)
        } else {
            let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
            let denom = (self.llp as u64) * 1_000_000u64;
            div_u64_by_u16(
                div_u64_by_1_000_000(num.saturating_add(denom / 2)),
                self.llp,
            )
        };
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > FLL_MAX as u64 {
            FLL_MAX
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
            let num = (lines as u64) * (self.llp as u64);
            div_u64_by_u16(num.saturating_add(200), 400)
        } else {
            let num = (lines as u64) * (self.llp as u64) * 1_000_000u64;
            div_u64_fallback(num.saturating_add(rate / 2), rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for `fll`.
    pub const fn frame_rate_hz_x10(self, fll: u16) -> u32 {
        let denom = (self.llp as u64) * (fll as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(div_u64_by_u16(num.saturating_add(denom / 2), self.llp), fll);
        if hz_x10 > u32::MAX as u64 {
            u32::MAX
        } else {
            hz_x10 as u32
        }
    }

    /// Nominal frame rate in tenths of a hertz at [`default_fll`](Self::default_fll).
    pub const fn default_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.default_fll)
    }

    /// Maximum achievable frame rate in tenths of a hertz at [`min_fll`](Self::min_fll).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_fll)
    }

    /// Computes `FLL` for target `fps_x10` (`Hz * 10`), clamped to `[min_fll, FLL_MAX]`.
    pub const fn fll_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
        if fps_x10 == 0 || self.llp == 0 {
            return None;
        }
        let denom = (self.llp as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), self.llp);
        let fll = if fps_x10 <= u16::MAX as u32 {
            div_u64_by_u16(step1, fps_x10 as u16)
        } else {
            div_u64_fallback(step1, fps_x10 as u64)
        };
        let min = self.min_fll as u64;
        let max = FLL_MAX as u64;
        if fll < min {
            Some(self.min_fll)
        } else if fll > max {
            Some(FLL_MAX)
        } else {
            Some(fll as u16)
        }
    }
}

/// Built-in Sony CCS test pattern modes (`reg::TEST_PATTERN_HI`, `0x0600..=0x0601`).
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
    /// Pseudo-random PN9 (`4`).
    Pn9 = 4,
}

/// Static sensor configuration for [`Imx519::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default).
    pub address: u8,
    /// Initial horizontal mirror state.
    pub hflip: bool,
    /// Initial vertical flip state.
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

    /// Sets initial horizontal mirror and vertical flip state.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into a Sony IMX519
/// 10-bit analog gain register code (`0..=960`, where `gain = 1024 / (1024 - code)`).
pub const fn gain_q8_to_analog_reg(gain_q8: u16) -> u16 {
    if gain_q8 <= 256 {
        return AGAIN_MIN;
    }
    let g = gain_q8 as u32;
    let inv = (262_144u32 + (g >> 1)) / g;
    if inv >= 1_024 {
        AGAIN_MIN
    } else {
        let code = 1_024 - inv;
        if code > AGAIN_MAX as u32 {
            AGAIN_MAX
        } else {
            code as u16
        }
    }
}

/// Converts a Sony IMX519 analog gain code (`0..=960`) back into Q8.8 (`256` = `1.0x`).
pub const fn analog_reg_to_gain_q8(code: u16) -> u16 {
    let clamped = if code > AGAIN_MAX { AGAIN_MAX } else { code } as u32;
    let denom = 1_024 - clamped;
    ((262_144u32 + (denom >> 1)) / denom) as u16
}

/// Generic Sony IMX519 16 MP 2-lane MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Imx519<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    fll: u16,
    exposure_lines: u16,
    again: u16,
    dgain: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Imx519<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full4656x3496Fps9.info();
        Ok(Self {
            bus,
            config,
            mode,
            fll: mode.default_fll,
            exposure_lines: mode.default_fll - EXPOSURE_MARGIN,
            again: AGAIN_MIN,
            dgain: DGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1A`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full4656x3496Fps9.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                hflip: false,
                vflip: false,
            },
            mode,
            fll: mode.default_fll,
            exposure_lines: mode.default_fll - EXPOSURE_MARGIN,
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

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current vertical frame length (`FRAME_LENGTH_LINES`).
    pub const fn fll(&self) -> u16 {
        self.fll
    }

    /// Returns the current coarse integration time in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current Sony 10-bit analog gain register code (`0..=960`).
    pub const fn analog_gain_reg(&self) -> u16 {
        self.again
    }

    /// Returns the current Q8.8 digital gain register code (`0x0100..=0x0FFF`).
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
        let max = self.fll.saturating_sub(EXPOSURE_MARGIN).max(EXPOSURE_MIN);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn orientation_byte(&self) -> u8 {
        let mut v = 0u8;
        if self.hflip {
            v |= reg::ORIENT_HFLIP;
        }
        if self.vflip {
            v |= reg::ORIENT_VFLIP;
        }
        v
    }
}

impl<I: I2c> Imx519<I> {
    /// Reads the 16-bit big-endian product ID (`0x0016`/`0x0017`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes `0x0016`/`0x0017`, returning `Status::NO_DEVICE` if not [`CHIP_ID`] (`0x0519`).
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

    /// Probes, soft-resets, programs 2-lane MIPI, readout window, binning, `LLP`/`FLL`,
    /// orientation, default exposure, and unity analog/digital gain while remaining in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info();
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.write_reg(reg::CSI_LANE_MODE, 0x01)?;
        self.write_u16_be(reg::X_ADD_STA_HI, info.x_start)?;
        self.write_u16_be(reg::Y_ADD_STA_HI, info.y_start)?;
        self.write_u16_be(reg::X_ADD_END_HI, info.x_end)?;
        self.write_u16_be(reg::Y_ADD_END_HI, info.y_end)?;
        self.write_u16_be(reg::X_OUT_SIZE_HI, info.width)?;
        self.write_u16_be(reg::Y_OUT_SIZE_HI, info.height)?;
        self.write_reg(reg::BINNING_MODE, info.binning_mode)?;
        self.write_reg(reg::BINNING_TYPE, info.binning_type)?;
        self.write_u16_be(reg::LINE_LENGTH_PCK_HI, info.llp)?;
        self.write_u16_be(reg::FRAME_LENGTH_LINES_HI, info.default_fll)?;
        self.mode = info;
        self.fll = info.default_fll;
        self.exposure_lines = self.clamped_exposure(info.default_fll - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte())?;
        self.write_u16_be(reg::COARSE_INTEGRATION_TIME_HI, self.exposure_lines)?;
        self.write_u16_be(reg::ANA_GAIN_GLOBAL_HI, self.again)?;
        self.write_u16_be(reg::DIG_GAIN_GLOBAL_HI, self.dgain)?;
        self.write_u16_be(reg::TEST_PATTERN_HI, TestPattern::Disabled as u16)?;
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
        self.fll = mode.default_fll;
        self.exposure_lines = self.clamped_exposure(self.fll.saturating_sub(EXPOSURE_MARGIN));
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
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

    /// Sets vertical frame length (`FRAME_LENGTH_LINES`), clamped to `[mode.min_fll, FLL_MAX]`,
    /// re-clamping exposure if needed.
    pub fn set_fll(&mut self, fll: u16) -> Result<u16> {
        let clamped = fll.clamp(self.mode.min_fll, FLL_MAX);
        self.write_u16_be(reg::FRAME_LENGTH_LINES_HI, clamped)?;
        self.fll = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_u16_be(reg::COARSE_INTEGRATION_TIME_HI, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts `FRAME_LENGTH_LINES` for target `fps_x10` (`Hz * 10`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_fll = self
            .mode
            .fll_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_fll(target_fll)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets `COARSE_INTEGRATION_TIME` in whole lines, clamped to `[EXPOSURE_MIN, fll - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_u16_be(reg::COARSE_INTEGRATION_TIME_HI, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets Sony 10-bit `ANA_GAIN_GLOBAL` register code (`0..=960`, clamped).
    pub fn set_analog_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.min(AGAIN_MAX);
        self.write_u16_be(reg::ANA_GAIN_GLOBAL_HI, clamped)?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Sets Q8.8 `DIG_GAIN_GLOBAL` register code (`0x0100..=0x0FFF`, clamped).
    pub fn set_digital_gain_reg(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_u16_be(reg::DIG_GAIN_GLOBAL_HI, clamped)?;
        self.dgain = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 (`256` = `1.0x`), returning the Sony analog gain code applied.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analog_gain_reg(gain_q8_to_analog_reg(gain_q8))
    }

    /// Atomically updates exposure, analog gain, and digital gain via `GROUPED_PARAMETER_HOLD` (`0x0104`).
    pub fn set_exposure_and_gains_grouped(
        &mut self,
        lines: u16,
        again: u16,
        dgain: u16,
    ) -> Result<(u16, u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let ag = again.min(AGAIN_MAX);
        let dg = dgain.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_reg(reg::GROUPED_PARAMETER_HOLD, 0x01)?;
        self.write_u16_be(reg::COARSE_INTEGRATION_TIME_HI, exp)?;
        self.write_u16_be(reg::ANA_GAIN_GLOBAL_HI, ag)?;
        self.write_u16_be(reg::DIG_GAIN_GLOBAL_HI, dg)?;
        self.write_reg(reg::GROUPED_PARAMETER_HOLD, 0x00)?;
        self.exposure_lines = exp;
        self.again = ag;
        self.dgain = dg;
        Ok((exp, ag, dg))
    }

    /// Enables or disables horizontal mirror (`IMAGE_ORIENTATION` bit 0) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        if let Err(e) = self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte()) {
            self.hflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables vertical flip (`IMAGE_ORIENTATION` bit 1) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        if let Err(e) = self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte()) {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Enables or disables the built-in test pattern generator (`TEST_PATTERN`, `0x0600..=0x0601`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16_be(reg::TEST_PATTERN_HI, pattern as u16)?;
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
}

impl<I: I2c> CameraControl for Imx519<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx519::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx519::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx519::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx519::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx519::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx519::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx519::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx519<I> {
    /// Async twin of [`read_chip_id`](Self::read_chip_id).
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
        Ok(u16::from_be_bytes([hi, lo]))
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
        let info = mode.info();
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.write_reg_async(reg::CSI_LANE_MODE, 0x01).await?;
        self.write_u16_be_async(reg::X_ADD_STA_HI, info.x_start)
            .await?;
        self.write_u16_be_async(reg::Y_ADD_STA_HI, info.y_start)
            .await?;
        self.write_u16_be_async(reg::X_ADD_END_HI, info.x_end)
            .await?;
        self.write_u16_be_async(reg::Y_ADD_END_HI, info.y_end)
            .await?;
        self.write_u16_be_async(reg::X_OUT_SIZE_HI, info.width)
            .await?;
        self.write_u16_be_async(reg::Y_OUT_SIZE_HI, info.height)
            .await?;
        self.write_reg_async(reg::BINNING_MODE, info.binning_mode)
            .await?;
        self.write_reg_async(reg::BINNING_TYPE, info.binning_type)
            .await?;
        self.write_u16_be_async(reg::LINE_LENGTH_PCK_HI, info.llp)
            .await?;
        self.write_u16_be_async(reg::FRAME_LENGTH_LINES_HI, info.default_fll)
            .await?;
        self.mode = info;
        self.fll = info.default_fll;
        self.exposure_lines = self.clamped_exposure(info.default_fll - EXPOSURE_MARGIN);
        self.again = AGAIN_MIN;
        self.dgain = DGAIN_MIN;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await?;
        self.write_u16_be_async(reg::COARSE_INTEGRATION_TIME_HI, self.exposure_lines)
            .await?;
        self.write_u16_be_async(reg::ANA_GAIN_GLOBAL_HI, self.again)
            .await?;
        self.write_u16_be_async(reg::DIG_GAIN_GLOBAL_HI, self.dgain)
            .await?;
        self.write_u16_be_async(reg::TEST_PATTERN_HI, TestPattern::Disabled as u16)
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
        self.fll = mode.default_fll;
        self.exposure_lines = self.clamped_exposure(self.fll.saturating_sub(EXPOSURE_MARGIN));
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

    /// Async twin of [`set_fll`](Self::set_fll).
    pub async fn set_fll_async(&mut self, fll: u16) -> Result<u16> {
        let clamped = fll.clamp(self.mode.min_fll, FLL_MAX);
        self.write_u16_be_async(reg::FRAME_LENGTH_LINES_HI, clamped)
            .await?;
        self.fll = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_u16_be_async(reg::COARSE_INTEGRATION_TIME_HI, exp)
                .await?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_fll = self
            .mode
            .fll_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_fll_async(target_fll).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_u16_be_async(reg::COARSE_INTEGRATION_TIME_HI, clamped)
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
        self.write_u16_be_async(reg::ANA_GAIN_GLOBAL_HI, clamped)
            .await?;
        self.again = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_digital_gain_reg`](Self::set_digital_gain_reg).
    pub async fn set_digital_gain_reg_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DGAIN_MIN, DGAIN_MAX);
        self.write_u16_be_async(reg::DIG_GAIN_GLOBAL_HI, clamped)
            .await?;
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
        self.write_reg_async(reg::GROUPED_PARAMETER_HOLD, 0x01)
            .await?;
        self.write_u16_be_async(reg::COARSE_INTEGRATION_TIME_HI, exp)
            .await?;
        self.write_u16_be_async(reg::ANA_GAIN_GLOBAL_HI, ag).await?;
        self.write_u16_be_async(reg::DIG_GAIN_GLOBAL_HI, dg).await?;
        self.write_reg_async(reg::GROUPED_PARAMETER_HOLD, 0x00)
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
            .write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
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
            .write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await
        {
            self.vflip = prev;
            return Err(e);
        }
        Ok(())
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16_be_async(reg::TEST_PATTERN_HI, pattern as u16)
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
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx519<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx519::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx519::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx519::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx519::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx519::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx519::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx519::set_vflip_async(self, flip).await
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
        let full = Mode::Full4656x3496Fps9.info();
        assert_eq!(full.default_fps_x10(), 90);
        assert_eq!(full.fll_for_fps_x10(0), None);

        let bin = Mode::Binned2328x1748Fps30.info();
        assert_eq!(bin.default_fps_x10(), 300);

        let hd60 = Mode::Hd1920x1080Fps60.info();
        assert_eq!(hd60.default_fps_x10(), 600);
        assert_eq!(hd60.lines_to_exposure_us(320), 4_000);
        assert_eq!(hd60.exposure_us_to_lines(4_000), 320);

        let hd120 = Mode::Hd1280x720Fps120.info();
        assert_eq!(hd120.default_fps_x10(), 1_200);
        assert_eq!(hd120.lines_to_exposure_us(400), 4_000);
        assert_eq!(hd120.exposure_us_to_lines(4_000), 400);

        // Sony 10-bit analog gain formula.
        assert_eq!(gain_q8_to_analog_reg(0), 0);
        assert_eq!(gain_q8_to_analog_reg(256), 0);
        assert_eq!(gain_q8_to_analog_reg(512), 512);
        assert_eq!(gain_q8_to_analog_reg(1_024), 768);
        assert_eq!(gain_q8_to_analog_reg(4_096), AGAIN_MAX);
        assert_eq!(gain_q8_to_analog_reg(u16::MAX), AGAIN_MAX);
        assert_eq!(analog_reg_to_gain_q8(0), 256);
        assert_eq!(analog_reg_to_gain_q8(512), 512);
        assert_eq!(analog_reg_to_gain_q8(960), 4_096);
    }
}
