//! Generic, board-agnostic Novatek NT99141 1 MP 720p (`1280x720`) parallel DVP CMOS image
//! sensor driver over I2C (`0x2A`, 16-bit big-endian register addresses and 8-bit values).
//!
//! Status: `untested on board`.
//!
//! Supports `720p 1280x720`, `VGA 640x480`, and `QVGA 320x240` resolution presets across `YUYV`,
//! `UYVY`, `RGB565`, and `JPEG` pixel formats, software standby/stream, 16-bit manual exposure
//! (`0x3012`/`0x3013`), octave+fine analog gain (`0x301D`, `1.0x..=15.5x`), VTS frame-rate
//! control (`0x300A`/`0x300B`), manual vs automatic AE/AGC (`0x32BB`), horizontal mirror /
//! vertical flip (`0x3022`), color-bar test patterns (`0x32F1`), and caller-supplied
//! initialization tables via [`Nt99141::init_with_table`]. All exposure, VTS, frame-rate, and
//! analog-gain conversions use pure 32-bit integer arithmetic with zero floating-point codegen,
//! zero `__udivdi3`, and zero steady-state heap allocations. Implements [`CameraControl`] and
//! [`AsyncCameraControl`].
//!
//! Register addresses, 7-bit I2C address (`0x2A`), chip ID (`0x3000 = 0x14`, `0x3001 = 0x10`),
//! VTS/HTS (`0x300A..=0x300D`), manual exposure (`0x3012`/`0x3013`), analog gain (`0x301D`),
//! soft reset (`0x3021`), orientation (`0x3022`), standby (`0x3060`), scaler output registers
//! (`0x32BF..=0x32C2`), output format (`0x32F0`), and test pattern (`0x32F1`) are transcribed
//! from the Novatek NT99141 Datasheet and open-source MCU NT99141 drivers.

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

/// Default 7-bit I2C slave address of the NT99141 (`0x2A`; 8-bit `0x54`/`0x55`).
pub const DEFAULT_ADDRESS: u8 = 0x2A;

/// Expected 16-bit chip ID (`0x3000 = 0x14`, `0x3001 = 0x10`).
pub const CHIP_ID: u16 = 0x1410;

/// Full active array width (`1280`).
pub const ARRAY_WIDTH: u16 = 1280;
/// Full active array height (`720`).
pub const ARRAY_HEIGHT: u16 = 720;

/// Nominal internal pixel clock rate in Hz (`36 MHz`).
pub const PIXEL_RATE_36MHZ_HZ: u32 = 36_000_000;
/// Alternate low-power pixel clock rate in Hz (`24 MHz`).
pub const PIXEL_RATE_24MHZ_HZ: u32 = 24_000_000;

/// Maximum 16-bit vertical total size (`VTS`).
pub const VTS_MAX: u16 = 0xFFFF;
/// Minimum manual exposure in whole lines (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Minimum `GLOBAL_GAIN` (`0x301D`) register code (`0x00` = `1.0x`).
pub const GAIN_MIN: u8 = 0x00;
/// Maximum `GLOBAL_GAIN` (`0x301D`) register code (`0x7F` = `15.5x`).
pub const GAIN_MAX: u8 = 0x7F;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Novatek NT99141 16-bit register map.
pub mod reg {
    /// Chip ID high byte (`0x14`).
    pub const CHIP_ID_H: u16 = 0x3000;
    /// Chip ID low byte (`0x10`).
    pub const CHIP_ID_L: u16 = 0x3001;
    /// Active window Y start high byte.
    pub const Y_START_H: u16 = 0x3002;
    /// Active window X start high byte.
    pub const X_START_H: u16 = 0x3004;
    /// Active window Y end high byte.
    pub const Y_END_H: u16 = 0x3006;
    /// Active window X end high byte.
    pub const X_END_H: u16 = 0x3008;
    /// Vertical total lines (`VTS`) high byte.
    pub const VTS_H: u16 = 0x300A;
    /// Horizontal total pixel clocks (`HTS`) high byte.
    pub const HTS_H: u16 = 0x300C;
    /// Manual 16-bit exposure high byte.
    pub const EXPOSURE_H: u16 = 0x3012;
    /// Manual 16-bit exposure low byte.
    pub const EXPOSURE_L: u16 = 0x3013;
    /// Analog global gain (`[6:4]` octave doublers, `[3:0]` fine `1/16x`).
    pub const GLOBAL_GAIN: u16 = 0x301D;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFT_RESET: u16 = 0x3021;
    /// Image orientation (`bit 1` HFLIP, `bit 0` VFLIP).
    pub const ORIENTATION: u16 = 0x3022;
    /// DVP pad output control (`0xFF` active, `0x00` tri-state).
    pub const PAD_OUTPUT_CTRL: u16 = 0x3052;
    /// Software standby control (`0x00` active streaming, `0x01` standby).
    pub const STANDBY_CTRL: u16 = 0x3060;
    /// Scaler/format register update latch (`0x01` commit).
    pub const COMMIT_CTRL: u16 = 0x3069;
    /// Automatic exposure/gain control (`0x00` manual, `0x87` auto AE/AGC).
    pub const AE_CTRL: u16 = 0x32BB;
    /// Scaler output width high byte.
    pub const OUT_WIDTH_H: u16 = 0x32BF;
    /// Scaler output height high byte.
    pub const OUT_HEIGHT_H: u16 = 0x32C1;
    /// Output pixel format (`0x01` YUYV, `0x03` UYVY, `0x61` RGB565, `0x0F` JPEG).
    pub const OUTPUT_FORMAT: u16 = 0x32F0;
    /// Built-in test pattern (`0x00` off, `0x05` color bars, `0x04` fade bars).
    pub const TEST_PATTERN: u16 = 0x32F1;

    /// `ORIENTATION` horizontal mirror bit (`bit 1`).
    pub const ORIENT_HFLIP: u8 = 1 << 1;
    /// `ORIENTATION` vertical flip bit (`bit 0`).
    pub const ORIENT_VFLIP: u8 = 1 << 0;
    /// `AE_CTRL` auto AE/AGC enabled byte.
    pub const AE_AUTO: u8 = 0x87;
    /// `AE_CTRL` manual exposure/gain byte.
    pub const AE_MANUAL: u8 = 0x00;
}

/// One 16-bit register address / 8-bit value entry for initialization tables.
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

/// Supported NT99141 output pixel formats (`reg::OUTPUT_FORMAT`, `0x32F0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 16-bit YUV 4:2:2 `YUYV` (`0x01`).
    Yuyv,
    /// 16-bit YUV 4:2:2 `UYVY` (`0x03`).
    Uyvy,
    /// 16-bit `RGB565` (`0x61`).
    #[default]
    Rgb565,
    /// Compressed `JPEG` stream (`0x0F`).
    Jpeg,
}

impl PixelFormat {
    /// Returns the `OUTPUT_FORMAT` (`0x32F0`) register value.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Yuyv => 0x01,
            Self::Uyvy => 0x03,
            Self::Rgb565 => 0x61,
            Self::Jpeg => 0x0F,
        }
    }
}

/// Built-in test pattern modes (`reg::TEST_PATTERN`, `0x32F1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal pixel array readout (`0x00`).
    #[default]
    Disabled,
    /// 8-bar color bars (`0x05`).
    ColorBars,
    /// Fade-to-gray color bars (`0x04`).
    FadeColorBars,
}

impl TestPattern {
    /// Returns the `TEST_PATTERN` (`0x32F1`) register byte.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Disabled => 0x00,
            Self::ColorBars => 0x05,
            Self::FadeColorBars => 0x04,
        }
    }
}

/// Built-in NT99141 resolution presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full 720p `1280x720` @ 30.0 FPS (`36 MHz`, `HTS = 1600`, `VTS = 750`).
    #[default]
    Hd720p1280x720,
    /// Scaled VGA `640x480` @ 30.0 FPS default, up to 60.0 FPS (`HTS = 1200`, `VTS = 1000`, `min = 500`).
    Vga640x480,
    /// Scaled QVGA `320x240` @ 60.0 FPS default, up to 120.0 FPS (`HTS = 1200`, `VTS = 500`, `min = 250`).
    Qvga320x240,
}

impl Mode {
    /// Returns timing and scaler geometry at `pixel_rate_hz`.
    pub const fn info_with_clock(self, pixel_rate_hz: u32) -> ModeInfo {
        match self {
            Self::Hd720p1280x720 => ModeInfo {
                width: 1280,
                height: 720,
                hts: 1_600,
                default_vts: 750,
                min_vts: 750,
                pixel_rate_hz,
            },
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hts: 1_200,
                default_vts: 1_000,
                min_vts: 500,
                pixel_rate_hz,
            },
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hts: 1_200,
                default_vts: 500,
                min_vts: 250,
                pixel_rate_hz,
            },
        }
    }

    /// Returns metadata at the nominal `36 MHz` pixel clock.
    pub const fn info(self) -> ModeInfo {
        self.info_with_clock(PIXEL_RATE_36MHZ_HZ)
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
        let lines = if self.pixel_rate_hz == PIXEL_RATE_36MHZ_HZ {
            let num = (exposure_us as u64) * 36u64;
            div_u64_by_u16(num.saturating_add((self.hts as u64) / 2), self.hts)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (exposure_us as u64) * 24u64;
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
        let us = if self.pixel_rate_hz == PIXEL_RATE_36MHZ_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(18), 36)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (lines as u64) * (self.hts as u64);
            div_u64_by_u16(num.saturating_add(12), 24)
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

/// Static sensor hardware configuration for [`Nt99141::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C slave address (`0x2A` default).
    pub address: u8,
    /// Internal pixel clock rate in Hz (default `36_000_000`).
    pub pixel_rate_hz: u32,
    /// Output pixel format (`Yuyv`, `Uyvy`, `Rgb565`, or `Jpeg`).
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
            pixel_rate_hz: PIXEL_RATE_36MHZ_HZ,
            format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and `36 MHz` RGB565 defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            pixel_rate_hz: PIXEL_RATE_36MHZ_HZ,
            format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets the output [`PixelFormat`].
    pub const fn with_format(mut self, format: PixelFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets the pixel clock rate in Hz.
    pub const fn with_pixel_rate_hz(mut self, pixel_rate_hz: u32) -> Self {
        self.pixel_rate_hz = pixel_rate_hz;
        self
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`, `3968` = `15.5x`) into
/// an NT99141 `GLOBAL_GAIN` (`0x301D`) code `(coarse_bits << 4) | fine` (`0x00..=0x7F`), where
/// `gain = 2^oct * (1 + fine / 16)`.
pub const fn gain_q8_to_reg(gain_q8: u16) -> u8 {
    if gain_q8 <= 256 {
        return GAIN_MIN;
    }
    let target = gain_q8 as u32;
    let mut oct: u32 = 0;
    let mut base: u32 = 256;
    while oct < 3 && (base << 1) <= target {
        oct += 1;
        base <<= 1;
    }
    let coarse = ((1u32 << oct) - 1) as u8;
    let rem = target - base;
    let fine = ((rem << 4) + (base >> 1)) / base;
    if fine >= 16 {
        if oct < 3 {
            (((1u32 << (oct + 1)) - 1) as u8) << 4
        } else {
            GAIN_MAX
        }
    } else {
        (coarse << 4) | (fine as u8)
    }
}

/// Converts an NT99141 `GLOBAL_GAIN` (`0x301D`) register byte back into Q8.8 linear gain.
pub const fn gain_reg_to_q8(reg_val: u8) -> u16 {
    let coarse_bits = (reg_val >> 4) & 0x07;
    let oct = coarse_bits.count_ones();
    let fine = (reg_val & 0x0F) as u32;
    let base = 256u32 << oct;
    (base + ((base * fine) >> 4)) as u16
}

/// Generic Novatek NT99141 1 MP 720p parallel DVP CMOS camera driver.
#[derive(Debug)]
pub struct Nt99141<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    format: PixelFormat,
    vts: u16,
    exposure_lines: u16,
    gain_reg: u8,
    ae_enabled: bool,
    hflip: bool,
    vflip: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Nt99141<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or
    /// `config.pixel_rate_hz == 0`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) || config.pixel_rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Hd720p1280x720.info_with_clock(config.pixel_rate_hz);
        Ok(Self {
            bus,
            config,
            mode,
            format: config.format,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_reg: GAIN_MIN,
            ae_enabled: false,
            hflip: config.hflip,
            vflip: config.vflip,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x2A`, 36 MHz RGB565 defaults).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Hd720p1280x720.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                pixel_rate_hz: PIXEL_RATE_36MHZ_HZ,
                format: PixelFormat::Rgb565,
                hflip: false,
                vflip: false,
            },
            mode,
            format: PixelFormat::Rgb565,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_reg: GAIN_MIN,
            ae_enabled: false,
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

    /// Returns the active [`PixelFormat`].
    pub const fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// Returns the current vertical total size (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current 16-bit exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `GLOBAL_GAIN` (`0x301D`) register byte.
    pub const fn gain_reg(&self) -> u8 {
        self.gain_reg
    }

    /// Returns whether on-chip auto exposure/gain is enabled.
    pub const fn ae_enabled(&self) -> bool {
        self.ae_enabled
    }

    /// Returns whether horizontal mirror is enabled.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Returns whether vertical flip is enabled.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns whether DVP streaming is active.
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

impl<I: I2c> Nt99141<I> {
    /// Reads the 16-bit chip ID (`0x3000`/`0x3001`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_H)?;
        let lo = self.read_reg(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x1410`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues software reset (`0x3021 = 0x01`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFT_RESET, 0x01)?;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures capture window, scaler output size, HTS/VTS, pixel format,
    /// flips, manual exposure/gain, and leaves the sensor in standby (`streaming = false`).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.ae_enabled = false;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg(reg::STANDBY_CTRL, 0x01)?;
        self.write_reg(reg::PAD_OUTPUT_CTRL, 0x00)?;
        self.write_u16_be(reg::Y_START_H, 0)?;
        self.write_u16_be(reg::X_START_H, 0)?;
        self.write_u16_be(reg::Y_END_H, ARRAY_HEIGHT - 1)?;
        self.write_u16_be(reg::X_END_H, ARRAY_WIDTH - 1)?;
        self.write_u16_be(reg::HTS_H, info.hts)?;
        self.write_u16_be(reg::VTS_H, self.vts)?;
        self.write_u16_be(reg::OUT_WIDTH_H, info.width)?;
        self.write_u16_be(reg::OUT_HEIGHT_H, info.height)?;
        self.write_reg(reg::OUTPUT_FORMAT, self.format.reg_value())?;
        self.write_reg(reg::ORIENTATION, self.orientation_byte())?;
        self.write_reg(reg::AE_CTRL, reg::AE_MANUAL)?;
        self.write_u16_be(reg::EXPOSURE_H, self.exposure_lines)?;
        self.write_reg(reg::GLOBAL_GAIN, self.gain_reg)?;
        self.write_reg(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())?;
        self.write_reg(reg::COMMIT_CTRL, 0x01)?;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied register table verbatim, applies `mode`
    /// metadata & flips, and leaves the sensor in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_reg(reg::ORIENTATION, self.orientation_byte())?;
        self.write_reg(reg::STANDBY_CTRL, 0x01)?;
        self.write_reg(reg::PAD_OUTPUT_CTRL, 0x00)?;
        Ok(())
    }

    /// Exits software standby and enables DVP output streaming.
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::PAD_OUTPUT_CTRL, 0xFF)?;
        self.write_reg(reg::STANDBY_CTRL, 0x00)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops DVP output and enters software standby.
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::STANDBY_CTRL, 0x01)?;
        self.write_reg(reg::PAD_OUTPUT_CTRL, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Updates output [`PixelFormat`] (`0x32F0`) and latches via `COMMIT_CTRL`.
    pub fn set_pixel_format(&mut self, format: PixelFormat) -> Result<()> {
        self.write_reg(reg::OUTPUT_FORMAT, format.reg_value())?;
        self.write_reg(reg::COMMIT_CTRL, 0x01)?;
        self.format = format;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`, re-clamping
    /// exposure if `VTS` shrinks.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_be(reg::VTS_H, clamped)?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_u16_be(reg::EXPOSURE_H, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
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

    /// Sets 16-bit manual exposure in whole lines (`0x3012`/`0x3013`).
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_u16_be(reg::EXPOSURE_H, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets raw `GLOBAL_GAIN` (`0x301D`) register byte, clamped to `[GAIN_MIN, GAIN_MAX]`.
    pub fn set_gain_reg(&mut self, reg_val: u8) -> Result<u8> {
        let clamped = reg_val.clamp(GAIN_MIN, GAIN_MAX);
        self.write_reg(reg::GLOBAL_GAIN, clamped)?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain_reg(reg_val)?;
        Ok(gain_reg_to_q8(reg_val))
    }

    /// Enables or disables on-chip automatic exposure/gain (`AE_CTRL`, `0x32BB`).
    pub fn set_ae_enabled(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled {
            reg::AE_AUTO
        } else {
            reg::AE_MANUAL
        };
        self.write_reg(reg::AE_CTRL, val)?;
        self.ae_enabled = enabled;
        Ok(())
    }

    /// Enables or disables horizontal mirror (`ORIENTATION` bit 1) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_reg(reg::ORIENTATION, self.orientation_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`ORIENTATION` bit 0) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_reg(reg::ORIENTATION, self.orientation_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Configures the built-in test pattern (`TEST_PATTERN`, `0x32F1`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN, pattern.reg_value())?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register value at 16-bit big-endian `register`.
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

    fn write_u16_be(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_reg, hi)?;
        self.write_reg(hi_reg + 1, lo)
    }
}

impl<I: I2c> CameraControl for Nt99141<I> {
    fn stream_on(&mut self) -> Result<()> {
        Nt99141::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Nt99141::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Nt99141::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Nt99141::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Nt99141::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Nt99141::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Nt99141::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Nt99141<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_H).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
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
        self.write_reg_async(reg::SOFT_RESET, 0x01).await?;
        self.streaming = false;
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
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.ae_enabled = false;
        self.test_pattern = TestPattern::Disabled;
        self.streaming = false;

        self.write_reg_async(reg::STANDBY_CTRL, 0x01).await?;
        self.write_reg_async(reg::PAD_OUTPUT_CTRL, 0x00).await?;
        self.write_u16_be_async(reg::Y_START_H, 0).await?;
        self.write_u16_be_async(reg::X_START_H, 0).await?;
        self.write_u16_be_async(reg::Y_END_H, ARRAY_HEIGHT - 1)
            .await?;
        self.write_u16_be_async(reg::X_END_H, ARRAY_WIDTH - 1)
            .await?;
        self.write_u16_be_async(reg::HTS_H, info.hts).await?;
        self.write_u16_be_async(reg::VTS_H, self.vts).await?;
        self.write_u16_be_async(reg::OUT_WIDTH_H, info.width)
            .await?;
        self.write_u16_be_async(reg::OUT_HEIGHT_H, info.height)
            .await?;
        self.write_reg_async(reg::OUTPUT_FORMAT, self.format.reg_value())
            .await?;
        self.write_reg_async(reg::ORIENTATION, self.orientation_byte())
            .await?;
        self.write_reg_async(reg::AE_CTRL, reg::AE_MANUAL).await?;
        self.write_u16_be_async(reg::EXPOSURE_H, self.exposure_lines)
            .await?;
        self.write_reg_async(reg::GLOBAL_GAIN, self.gain_reg)
            .await?;
        self.write_reg_async(reg::TEST_PATTERN, TestPattern::Disabled.reg_value())
            .await?;
        self.write_reg_async(reg::COMMIT_CTRL, 0x01).await?;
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
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_reg_async(reg::ORIENTATION, self.orientation_byte())
            .await?;
        self.write_reg_async(reg::STANDBY_CTRL, 0x01).await?;
        self.write_reg_async(reg::PAD_OUTPUT_CTRL, 0x00).await?;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::PAD_OUTPUT_CTRL, 0xFF).await?;
        self.write_reg_async(reg::STANDBY_CTRL, 0x00).await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::STANDBY_CTRL, 0x01).await?;
        self.write_reg_async(reg::PAD_OUTPUT_CTRL, 0x00).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: PixelFormat) -> Result<()> {
        self.write_reg_async(reg::OUTPUT_FORMAT, format.reg_value())
            .await?;
        self.write_reg_async(reg::COMMIT_CTRL, 0x01).await?;
        self.format = format;
        Ok(())
    }

    /// Async twin of [`set_vts`](Self::set_vts).
    pub async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16_be_async(reg::VTS_H, clamped).await?;
        self.vts = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_u16_be_async(reg::EXPOSURE_H, exp).await?;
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
        self.write_u16_be_async(reg::EXPOSURE_H, clamped).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_reg`](Self::set_gain_reg).
    pub async fn set_gain_reg_async(&mut self, reg_val: u8) -> Result<u8> {
        let clamped = reg_val.clamp(GAIN_MIN, GAIN_MAX);
        self.write_reg_async(reg::GLOBAL_GAIN, clamped).await?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let reg_val = gain_q8_to_reg(gain_q8);
        self.set_gain_reg_async(reg_val).await?;
        Ok(gain_reg_to_q8(reg_val))
    }

    /// Async twin of [`set_ae_enabled`](Self::set_ae_enabled).
    pub async fn set_ae_enabled_async(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled {
            reg::AE_AUTO
        } else {
            reg::AE_MANUAL
        };
        self.write_reg_async(reg::AE_CTRL, val).await?;
        self.ae_enabled = enabled;
        Ok(())
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_reg_async(reg::ORIENTATION, self.orientation_byte())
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
            .write_reg_async(reg::ORIENTATION, self.orientation_byte())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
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

    async fn write_u16_be_async(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_reg, hi).await?;
        self.write_reg_async(hi_reg + 1, lo).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Nt99141<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Nt99141::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Nt99141::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Nt99141::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Nt99141::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Nt99141::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Nt99141::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Nt99141::set_vflip_async(self, flip).await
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
        let hd = Mode::Hd720p1280x720.info();
        // 36_000_000 / (1600 * 750) = 30.0 fps -> 300
        assert_eq!(hd.max_fps_x10(), 300);
        assert_eq!(hd.vts_for_fps_x10(150), Some(1_500));
        assert_eq!(hd.frame_rate_hz_x10(1_500), 150);
        assert_eq!(hd.vts_for_fps_x10(0), None);
        // 90 lines @ 1600 / 36 MHz = 4_000 us exact
        assert_eq!(hd.lines_to_exposure_us(90), 4_000);
        assert_eq!(hd.exposure_us_to_lines(4_000), 90);

        let vga = Mode::Vga640x480.info();
        assert_eq!(vga.frame_rate_hz_x10(vga.default_vts), 300);
        assert_eq!(vga.max_fps_x10(), 600);

        let qvga = Mode::Qvga320x240.info();
        assert_eq!(qvga.frame_rate_hz_x10(qvga.default_vts), 600);
        assert_eq!(qvga.max_fps_x10(), 1_200);

        // Octave + fine analog gain encoding/decoding (1.0x..=15.5x)
        assert_eq!(gain_q8_to_reg(0), 0x00);
        assert_eq!(gain_q8_to_reg(256), 0x00);
        assert_eq!(gain_q8_to_reg(384), 0x08);
        assert_eq!(gain_q8_to_reg(512), 0x10);
        assert_eq!(gain_q8_to_reg(1_024), 0x30);
        assert_eq!(gain_q8_to_reg(2_048), 0x70);
        assert_eq!(gain_q8_to_reg(u16::MAX), 0x7F);
        assert_eq!(gain_reg_to_q8(0x00), 256);
        assert_eq!(gain_reg_to_q8(0x10), 512);
        assert_eq!(gain_reg_to_q8(0x30), 1_024);
        assert_eq!(gain_reg_to_q8(0x70), 2_048);
        assert_eq!(gain_reg_to_q8(0x7F), 3_968);
    }
}
