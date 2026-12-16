//! Generic, board-agnostic Sony IMX296 1.58 MP (`1456x1088`) global-shutter monochrome / color
//! 1-lane MIPI-CSI CMOS image sensor driver over I2C (`0x1A`, 16-bit big-endian register
//! addresses with little-endian multi-byte register fields).
//!
//! Status: `untested on board`.
//!
//! Supports full-array `1456x1088` @ 60.4 FPS and cropped `728x544` @ 117.6 FPS modes, internal
//! free-running vs external hardware trigger (`XTRIG`), atomic register group hold (`REGHOLD`),
//! `VMAX`/`SHS1` global-shutter exposure control, `0.1 dB` gain (`0..=480` = `0.0..=48.0 dB` via
//! pure-32-bit octave/LUT Q8.8 conversion), built-in pattern generator, and custom board tables
//! via [`Imx296::init_with_table`]. Operates purely in `#![no_std]` with zero floating-point
//! codegen, zero `__udivdi3`, and zero steady-state allocations. Implements [`CameraControl`] and
//! [`AsyncCameraControl`].
//!
//! Register addresses (`0x3000`, `0x3008`, `0x300B`, `0x3010..=0x3015`, `0x3038`, `0x3054`,
//! `0x308D..=0x308F`, `0x30A4..=0x30A5`, `0x3148`), 74.25 MHz pixel clock (`HMAX = 1100`,
//! `VMAX = 1118`), `SHS1 = VMAX - exposure` inversion, `0.1 dB` gain (`0..=480`), external
//! trigger control, and mono/color sensor-info detection are transcribed from Linux v6.12
//! `drivers/media/i2c/imx296.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the Sony IMX296 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;

/// Canonical Sony IMX296 model identifier (`0x0296`).
pub const CHIP_ID: u16 = 0x0296;
/// Raw Linux `imx296.c` `SENSOR_INFO` (`0x3148`) base ID (`0x4A00`; bit 15 = monochrome).
pub const SENSOR_INFO_IMX296: u16 = 0x4A00;
/// `SENSOR_INFO` bit 15: `1` = monochrome (`IMX296LLR`), `0` = color Bayer (`IMX296LQR`).
pub const SENSOR_INFO_MONO_BIT: u16 = 0x8000;

/// Full active pixel array width (1456).
pub const ARRAY_WIDTH: u16 = 1456;
/// Full active pixel array height (1088).
pub const ARRAY_HEIGHT: u16 = 1088;

/// Nominal pixel clock rate in Hz (`74.25 MHz = 16 * 15_625 * 297`, Linux `imx296.c`).
pub const PIXEL_RATE_HZ: u32 = 74_250_000;
/// Standard horizontal line length (`HMAX`, `1100` pixel clocks = `14.815 us/line`).
pub const DEFAULT_HMAX: u16 = 1_100;

/// Maximum 16-bit `VMAX` supported by integer timing helpers (20-bit hardware max `0xFFFFF`).
pub const VMAX_MAX: u16 = 0xFFFF;
/// Minimum whole-line exposure.
pub const EXPOSURE_MIN: u16 = 1;
/// Required shutter margin (`SHS1 >= 4`, so `exposure <= VMAX - 4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Maximum analog gain register code (`480` = `48.0 dB` in `0.1 dB` steps).
pub const GAIN_DB_X10_MAX: u16 = 480;

/// Standby-exit settle delay in milliseconds.
const STANDBY_WAIT_MS: u32 = 5;

/// Sony IMX296 16-bit register map (multi-byte values are LITTLE-ENDIAN; Linux v6.12 `imx296.c`).
pub mod reg {
    /// Control 00 (`bit 0` = `STANDBY`: `1` standby, `0` active).
    pub const CTRL00: u16 = 0x3000;
    /// Control 08 (`REGHOLD`: `0x01` hold, `0x00` release/apply).
    pub const CTRL08: u16 = 0x3008;
    /// Control 0A (`0xF0` active / `0xF1` standby).
    pub const CTRL0A: u16 = 0x300A;
    /// Control 0B (`bit 0` = `TRIGEN` external hardware trigger enable).
    pub const CTRL0B: u16 = 0x300B;
    /// Frame length (`VMAX`) 20-bit little-endian (`0x3010..=0x3012`).
    pub const VMAX_LO: u16 = 0x3010;
    /// Line length (`HMAX`) 16-bit little-endian (`0x3014..=0x3015`).
    pub const HMAX_LO: u16 = 0x3014;
    /// Pattern generator control (`0x00` off, `0x01` enabled).
    pub const PGCTRL: u16 = 0x3038;
    /// Pattern generator pattern select.
    pub const PG_PATTERN: u16 = 0x3039;
    /// Black level offset 16-bit little-endian (`0x003C` = 60).
    pub const BLKLEVEL_LO: u16 = 0x3054;
    /// Shutter delay (`SHS1 = VMAX - exposure_lines`) 20-bit little-endian (`0x308D..=0x308F`).
    pub const SHS1_LO: u16 = 0x308D;
    /// Analog gain 16-bit little-endian (`0..=480` in `0.1 dB` steps).
    pub const GAIN_LO: u16 = 0x30A4;
    /// Sensor info / model & mono-vs-color variant (`0x3148..=0x3149`, 16-bit LE).
    pub const SENSOR_INFO_LO: u16 = 0x3148;
    /// ROI crop X start 16-bit little-endian.
    pub const CROP_X_START_LO: u16 = 0x3304;
    /// ROI crop Y start 16-bit little-endian.
    pub const CROP_Y_START_LO: u16 = 0x3306;
    /// ROI crop width 16-bit little-endian.
    pub const CROP_WIDTH_LO: u16 = 0x3308;
    /// ROI crop height 16-bit little-endian.
    pub const CROP_HEIGHT_LO: u16 = 0x330A;

    /// `CTRL00` bit 0: standby (`1` = standby, `0` = operating).
    pub const CTRL00_STANDBY: u8 = 0x01;
    /// `CTRL0B` bit 0: external hardware trigger mode enable (`XTRIG`).
    pub const CTRL0B_TRIGEN: u8 = 0x01;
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

/// Silicon color-filter variant detected from `SENSOR_INFO` (`0x3148`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Variant {
    /// Monochrome global-shutter (`IMX296LLR`).
    #[default]
    Mono,
    /// Color RGGB Bayer global-shutter (`IMX296LQR`).
    Color,
}

/// Frame acquisition trigger source (`CTRL0B.TRIGEN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// Internal free-running frame timing.
    #[default]
    Internal,
    /// External hardware `XTRIG` pulse trigger.
    External,
}

/// Built-in Sony IMX296 global-shutter operating modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full-array `1456 x 1088` @ 60.4 FPS (`HMAX = 1100`, `VMAX = 1118`).
    #[default]
    Full1456x1088Fps60,
    /// Centered ROI `728 x 544` @ 117.6 FPS (`HMAX = 1100`, `VMAX = 574`).
    Crop728x544Fps118,
}

impl Mode {
    /// Returns the mode's ROI and pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Full1456x1088Fps60 => ModeInfo {
                width: 1_456,
                height: 1_088,
                crop_x: 0,
                crop_y: 0,
                hmax: DEFAULT_HMAX,
                default_vmax: 1_118,
                min_vmax: 1_118,
                pixel_rate_hz: PIXEL_RATE_HZ,
            },
            Self::Crop728x544Fps118 => ModeInfo {
                width: 728,
                height: 544,
                crop_x: 364,
                crop_y: 272,
                hmax: DEFAULT_HMAX,
                default_vmax: 574,
                min_vmax: 574,
                pixel_rate_hz: PIXEL_RATE_HZ,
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
    /// ROI X origin.
    pub crop_x: u16,
    /// ROI Y origin.
    pub crop_y: u16,
    /// Horizontal line length (`HMAX`) in pixel clocks.
    pub hmax: u16,
    /// Default frame length (`VMAX`) in lines.
    pub default_vmax: u16,
    /// Minimum safe `VMAX` in lines.
    pub min_vmax: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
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
            // 74_250_000 = 16 * 15_625 * 297 -> exact 32-bit chunked division.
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

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `604` = `60.4 fps`) for `vmax`.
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

/// Built-in pattern generator modes (`reg::PGCTRL` / `reg::PG_PATTERN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled,
    /// Solid constant gray.
    SolidColor,
    /// Vertical bars.
    VerticalBars,
    /// Horizontal bars.
    HorizontalBars,
    /// Diagonal bars.
    DiagonalBars,
}

impl TestPattern {
    const fn pg_regs(self) -> (u8, u8) {
        match self {
            Self::Disabled => (0x00, 0x00),
            Self::SolidColor => (0x01, 0x01),
            Self::VerticalBars => (0x01, 0x04),
            Self::HorizontalBars => (0x01, 0x0A),
            Self::DiagonalBars => (0x01, 0x0B),
        }
    }
}

/// Static sensor configuration for [`Imx296::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default).
    pub address: u8,
    /// Internal free-running vs external `XTRIG` trigger mode.
    pub trigger: TriggerMode,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            trigger: TriggerMode::Internal,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address`.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            trigger: TriggerMode::Internal,
        }
    }

    /// Sets the frame trigger source.
    pub const fn with_trigger(mut self, trigger: TriggerMode) -> Self {
        self.trigger = trigger;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an IMX296
/// `0.1 dB` gain register code (`0..=480` = `0.0..=48.0 dB`) using pure 32-bit integer arithmetic
/// and a 16-entry `20 * log10(1 + i/16)` table (accurate to `<= 0.1 dB`, zero floats).
pub const fn gain_q8_to_db_x10(gain_q8: u16) -> u16 {
    // 2000 * log10(1 + i/16) rounded to hundredths of a dB (`dB * 100`) for i in 0..=16.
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
    // Fractional index in [0..=16]: frac = round((gain_q8 - base) * 16 / base)
    let rem = (gain_q8 as u32) - base;
    let idx = (((rem << 4) + (base >> 1)) / base) as usize;
    let db_x100 = oct * 602 + FINE_DB_X100[idx];
    let db_x10 = ((db_x100 + 5) / 10) as u16;
    if db_x10 > GAIN_DB_X10_MAX {
        GAIN_DB_X10_MAX
    } else {
        db_x10
    }
}

/// Computes Sony Pregius `SHS1 = vmax - exposure_lines` (clamped so `shs1 >= EXPOSURE_MARGIN`).
pub const fn exposure_lines_to_shs1(vmax: u16, exposure_lines: u16) -> u16 {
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
    vmax.saturating_sub(clamped)
}

/// Decodes `SENSOR_INFO` (`0x3148`, 16-bit LE) into [`Variant`], accepting either Linux `imx296.c`
/// `0x4A00`/`0xCA00` silicon words or canonical `0x0296` ID words.
pub const fn decode_sensor_info(raw: u16) -> Result<Variant> {
    if raw == CHIP_ID {
        return Ok(Variant::Mono);
    }
    if (raw & 0x7FFF) == SENSOR_INFO_IMX296 {
        if (raw & SENSOR_INFO_MONO_BIT) != 0 {
            return Ok(Variant::Mono);
        }
        return Ok(Variant::Color);
    }
    Err(Status::NO_DEVICE)
}

/// Generic Sony IMX296 1.58 MP global-shutter MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Imx296<I> {
    bus: I,
    config: SensorConfig,
    variant: Variant,
    mode: ModeInfo,
    vmax: u16,
    exposure_lines: u16,
    gain_db_x10: u16,
    trigger: TriggerMode,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Imx296<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Full1456x1088Fps60.info();
        Ok(Self {
            bus,
            config,
            variant: Variant::Mono,
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
            gain_db_x10: 0,
            trigger: config.trigger,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1A`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Full1456x1088Fps60.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                trigger: TriggerMode::Internal,
            },
            variant: Variant::Mono,
            mode,
            vmax: mode.default_vmax,
            exposure_lines: mode.default_vmax - EXPOSURE_MARGIN,
            gain_db_x10: 0,
            trigger: TriggerMode::Internal,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the probed silicon variant ([`Variant::Mono`] or [`Variant::Color`]).
    pub const fn variant(&self) -> Variant {
        self.variant
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the current frame length (`VMAX`).
    pub const fn vmax(&self) -> u16 {
        self.vmax
    }

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current analog gain register code (`0..=480` in `0.1 dB` steps).
    pub const fn gain_db_x10(&self) -> u16 {
        self.gain_db_x10
    }

    /// Returns the active [`TriggerMode`].
    pub const fn trigger_mode(&self) -> TriggerMode {
        self.trigger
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
}

impl<I: I2c> Imx296<I> {
    /// Reads the raw 16-bit little-endian `SENSOR_INFO` (`0x3148`) word.
    pub fn read_sensor_info(&mut self) -> Result<u16> {
        let lo = self.read_reg(reg::SENSOR_INFO_LO)?;
        let hi = self.read_reg(reg::SENSOR_INFO_LO + 1)?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Probes `SENSOR_INFO` (`0x3148`), caches [`Variant`], and returns `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<Variant> {
        let raw = self.read_sensor_info()?;
        let variant = decode_sensor_info(raw)?;
        self.variant = variant;
        Ok(variant)
    }

    /// Probes the sensor, enters standby, configures ROI/HMAX/VMAX/SHS1/gain/trigger/black-level
    /// for `mode`, and waits 5 ms for standby settle.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.stream_off()?;
        delay.delay_ms(STANDBY_WAIT_MS);
        let info = mode.info();
        self.write_u16_le(reg::CROP_X_START_LO, info.crop_x)?;
        self.write_u16_le(reg::CROP_Y_START_LO, info.crop_y)?;
        self.write_u16_le(reg::CROP_WIDTH_LO, info.width)?;
        self.write_u16_le(reg::CROP_HEIGHT_LO, info.height)?;
        self.write_u16_le(reg::HMAX_LO, info.hmax)?;
        self.write_u24_le(reg::VMAX_LO, info.default_vmax as u32)?;
        self.write_u16_le(reg::BLKLEVEL_LO, 0x003C)?;
        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = self.clamped_exposure(info.default_vmax - EXPOSURE_MARGIN);
        self.gain_db_x10 = 0;
        let shs1 = exposure_lines_to_shs1(self.vmax, self.exposure_lines);
        self.write_u24_le(reg::SHS1_LO, shs1 as u32)?;
        self.write_u16_le(reg::GAIN_LO, 0)?;
        self.set_trigger_mode(self.trigger)?;
        self.streaming = false;
        Ok(())
    }

    /// Probes, enters standby, replays a caller-supplied register table verbatim, and applies `mode`.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.stream_off()?;
        delay.delay_ms(STANDBY_WAIT_MS);
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_db_x10 = 0;
        self.streaming = false;
        Ok(())
    }

    /// Configures internal free-running vs external `XTRIG` hardware trigger (`CTRL0B.TRIGEN`).
    pub fn set_trigger_mode(&mut self, trigger: TriggerMode) -> Result<()> {
        let val = match trigger {
            TriggerMode::Internal => 0x00,
            TriggerMode::External => reg::CTRL0B_TRIGEN,
        };
        self.write_reg(reg::CTRL0B, val)?;
        self.trigger = trigger;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`CTRL00 = 0x00`, `CTRL0A = 0xF0`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL00, 0x00)?;
        self.write_reg(reg::CTRL0A, 0xF0)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming into standby (`CTRL0A = 0xF1`, `CTRL00 = 0x01`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL0A, 0xF1)?;
        self.write_reg(reg::CTRL00, reg::CTRL00_STANDBY)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical frame length (`VMAX`), clamped to `[mode.min_vmax, VMAX_MAX]`, and updates `SHS1`.
    pub fn set_vmax(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        self.write_u24_le(reg::VMAX_LO, clamped as u32)?;
        self.vmax = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        let shs1 = exposure_lines_to_shs1(clamped, exp);
        self.write_u24_le(reg::SHS1_LO, shs1 as u32)?;
        self.exposure_lines = exp;
        Ok(clamped)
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

    /// Sets exposure in whole lines (`SHS1 = VMAX - lines`), clamped to `[EXPOSURE_MIN, vmax - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        let shs1 = exposure_lines_to_shs1(self.vmax, clamped);
        self.write_u24_le(reg::SHS1_LO, shs1 as u32)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets analog gain in tenths of a decibel (`0..=480` = `0.0..=48.0 dB`, clamped).
    pub fn set_gain_db_x10(&mut self, db_x10: u16) -> Result<u16> {
        let clamped = db_x10.min(GAIN_DB_X10_MAX);
        self.write_u16_le(reg::GAIN_LO, clamped)?;
        self.gain_db_x10 = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from a Q8.8 multiplier (`256` = `1.0x`), returning `0.1 dB` register code.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_db_x10(gain_q8_to_db_x10(gain_q8))
    }

    /// Atomically updates exposure and gain on the next frame boundary via `CTRL08` (`REGHOLD`).
    pub fn set_exposure_and_gain_grouped(&mut self, lines: u16, db_x10: u16) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = db_x10.min(GAIN_DB_X10_MAX);
        let shs1 = exposure_lines_to_shs1(self.vmax, exp);
        self.write_reg(reg::CTRL08, 0x01)?;
        self.write_u24_le(reg::SHS1_LO, shs1 as u32)?;
        self.write_u16_le(reg::GAIN_LO, gain)?;
        self.write_reg(reg::CTRL08, 0x00)?;
        self.exposure_lines = exp;
        self.gain_db_x10 = gain;
        Ok((exp, gain))
    }

    /// Enables or disables the built-in pattern generator (`PGCTRL`/`PG_PATTERN`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        let (en, pat) = pattern.pg_regs();
        self.write_reg(reg::PG_PATTERN, pat)?;
        self.write_reg(reg::PGCTRL, en)?;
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

    fn write_u16_le(&mut self, lo_register: u16, value: u16) -> Result<()> {
        let [b0, b1] = value.to_le_bytes();
        self.write_reg(lo_register, b0)?;
        self.write_reg(lo_register + 1, b1)
    }

    fn write_u24_le(&mut self, lo_register: u16, value: u32) -> Result<()> {
        let [b0, b1, b2, _] = value.to_le_bytes();
        self.write_reg(lo_register, b0)?;
        self.write_reg(lo_register + 1, b1)?;
        self.write_reg(lo_register + 2, b2)
    }
}

impl<I: I2c> CameraControl for Imx296<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx296::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx296::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx296::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx296::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx296::set_frame_rate_hz_x10(self, fps_x10)
    }

    /// IMX296 global-shutter readout has no hardware horizontal mirror; returns `NOT_SUPPORTED` if `true`.
    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        if flip {
            Err(Status::NOT_SUPPORTED)
        } else {
            Ok(())
        }
    }

    /// IMX296 global-shutter readout has no hardware vertical flip; returns `NOT_SUPPORTED` if `true`.
    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        if flip {
            Err(Status::NOT_SUPPORTED)
        } else {
            Ok(())
        }
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx296<I> {
    /// Async twin of [`read_sensor_info`](Self::read_sensor_info).
    pub async fn read_sensor_info_async(&mut self) -> Result<u16> {
        let lo = self.read_reg_async(reg::SENSOR_INFO_LO).await?;
        let hi = self.read_reg_async(reg::SENSOR_INFO_LO + 1).await?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<Variant> {
        let raw = self.read_sensor_info_async().await?;
        let variant = decode_sensor_info(raw)?;
        self.variant = variant;
        Ok(variant)
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.probe_async().await?;
        self.stream_off_async().await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;
        let info = mode.info();
        self.write_u16_le_async(reg::CROP_X_START_LO, info.crop_x)
            .await?;
        self.write_u16_le_async(reg::CROP_Y_START_LO, info.crop_y)
            .await?;
        self.write_u16_le_async(reg::CROP_WIDTH_LO, info.width)
            .await?;
        self.write_u16_le_async(reg::CROP_HEIGHT_LO, info.height)
            .await?;
        self.write_u16_le_async(reg::HMAX_LO, info.hmax).await?;
        self.write_u24_le_async(reg::VMAX_LO, info.default_vmax as u32)
            .await?;
        self.write_u16_le_async(reg::BLKLEVEL_LO, 0x003C).await?;
        self.mode = info;
        self.vmax = info.default_vmax;
        self.exposure_lines = self.clamped_exposure(info.default_vmax - EXPOSURE_MARGIN);
        self.gain_db_x10 = 0;
        let shs1 = exposure_lines_to_shs1(self.vmax, self.exposure_lines);
        self.write_u24_le_async(reg::SHS1_LO, shs1 as u32).await?;
        self.write_u16_le_async(reg::GAIN_LO, 0).await?;
        self.set_trigger_mode_async(self.trigger).await?;
        self.streaming = false;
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
        self.stream_off_async().await?;
        delay.delay_ms(STANDBY_WAIT_MS).await;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vmax = mode.default_vmax;
        self.exposure_lines = self.clamped_exposure(self.vmax.saturating_sub(EXPOSURE_MARGIN));
        self.gain_db_x10 = 0;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_trigger_mode`](Self::set_trigger_mode).
    pub async fn set_trigger_mode_async(&mut self, trigger: TriggerMode) -> Result<()> {
        let val = match trigger {
            TriggerMode::Internal => 0x00,
            TriggerMode::External => reg::CTRL0B_TRIGEN,
        };
        self.write_reg_async(reg::CTRL0B, val).await?;
        self.trigger = trigger;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL00, 0x00).await?;
        self.write_reg_async(reg::CTRL0A, 0xF0).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL0A, 0xF1).await?;
        self.write_reg_async(reg::CTRL00, reg::CTRL00_STANDBY)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_vmax`](Self::set_vmax).
    pub async fn set_vmax_async(&mut self, vmax: u16) -> Result<u16> {
        let clamped = vmax.clamp(self.mode.min_vmax, VMAX_MAX);
        self.write_u24_le_async(reg::VMAX_LO, clamped as u32)
            .await?;
        self.vmax = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        let shs1 = exposure_lines_to_shs1(clamped, exp);
        self.write_u24_le_async(reg::SHS1_LO, shs1 as u32).await?;
        self.exposure_lines = exp;
        Ok(clamped)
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
        let shs1 = exposure_lines_to_shs1(self.vmax, clamped);
        self.write_u24_le_async(reg::SHS1_LO, shs1 as u32).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_db_x10`](Self::set_gain_db_x10).
    pub async fn set_gain_db_x10_async(&mut self, db_x10: u16) -> Result<u16> {
        let clamped = db_x10.min(GAIN_DB_X10_MAX);
        self.write_u16_le_async(reg::GAIN_LO, clamped).await?;
        self.gain_db_x10 = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_db_x10_async(gain_q8_to_db_x10(gain_q8)).await
    }

    /// Async twin of [`set_exposure_and_gain_grouped`](Self::set_exposure_and_gain_grouped).
    pub async fn set_exposure_and_gain_grouped_async(
        &mut self,
        lines: u16,
        db_x10: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = db_x10.min(GAIN_DB_X10_MAX);
        let shs1 = exposure_lines_to_shs1(self.vmax, exp);
        self.write_reg_async(reg::CTRL08, 0x01).await?;
        self.write_u24_le_async(reg::SHS1_LO, shs1 as u32).await?;
        self.write_u16_le_async(reg::GAIN_LO, gain).await?;
        self.write_reg_async(reg::CTRL08, 0x00).await?;
        self.exposure_lines = exp;
        self.gain_db_x10 = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        let (en, pat) = pattern.pg_regs();
        self.write_reg_async(reg::PG_PATTERN, pat).await?;
        self.write_reg_async(reg::PGCTRL, en).await?;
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

    async fn write_u16_le_async(&mut self, lo_register: u16, value: u16) -> Result<()> {
        let [b0, b1] = value.to_le_bytes();
        self.write_reg_async(lo_register, b0).await?;
        self.write_reg_async(lo_register + 1, b1).await
    }

    async fn write_u24_le_async(&mut self, lo_register: u16, value: u32) -> Result<()> {
        let [b0, b1, b2, _] = value.to_le_bytes();
        self.write_reg_async(lo_register, b0).await?;
        self.write_reg_async(lo_register + 1, b1).await?;
        self.write_reg_async(lo_register + 2, b2).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx296<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx296::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx296::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx296::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx296::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx296::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        if flip {
            Err(Status::NOT_SUPPORTED)
        } else {
            Ok(())
        }
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        if flip {
            Err(Status::NOT_SUPPORTED)
        } else {
            Ok(())
        }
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
    fn mode_fps_exposure_shs1_and_db_gain_are_exact_integer() {
        let full = Mode::Full1456x1088Fps60.info();
        assert_eq!(full.max_fps_x10(), 604); // 60.4 fps
        assert_eq!(full.vmax_for_fps_x10(300), Some(2_250)); // 30.0 fps exact!
        assert_eq!(full.frame_rate_hz_x10(2_250), 300);
        assert_eq!(full.vmax_for_fps_x10(0), None);

        let crop = Mode::Crop728x544Fps118.info();
        assert_eq!(crop.max_fps_x10(), 1_176); // 117.6 fps

        // 1 line = 1100 / 74.25 MHz = 14.8148 us; 270 lines = 4000 us EXACT!
        assert_eq!(full.lines_to_exposure_us(270), 4_000);
        assert_eq!(full.exposure_us_to_lines(4_000), 270);

        // SHS1 = VMAX - exposure_lines
        assert_eq!(exposure_lines_to_shs1(1_118, 270), 848);
        assert_eq!(exposure_lines_to_shs1(1_118, 2_000), 4); // clamped to EXPOSURE_MARGIN

        // Q8.8 -> 0.1 dB gain LUT
        assert_eq!(gain_q8_to_db_x10(256), 0); // 1.0x = 0.0 dB
        assert_eq!(gain_q8_to_db_x10(512), 60); // 2.0x = 6.0 dB
        assert_eq!(gain_q8_to_db_x10(1_024), 120); // 4.0x = 12.0 dB
        assert_eq!(gain_q8_to_db_x10(2_048), 181); // 8.0x = 18.1 dB
        assert_eq!(gain_q8_to_db_x10(4_096), 241); // 16.0x = 24.1 dB
        assert_eq!(gain_q8_to_db_x10(u16::MAX), GAIN_DB_X10_MAX);

        assert_eq!(decode_sensor_info(CHIP_ID), Ok(Variant::Mono));
        assert_eq!(decode_sensor_info(SENSOR_INFO_IMX296), Ok(Variant::Color));
        assert_eq!(
            decode_sensor_info(SENSOR_INFO_IMX296 | SENSOR_INFO_MONO_BIT),
            Ok(Variant::Mono)
        );
        assert_eq!(decode_sensor_info(0x1234), Err(Status::NO_DEVICE));
    }
}
