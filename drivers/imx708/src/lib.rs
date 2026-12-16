//! Generic, board-agnostic Sony IMX708 11.9 MP 2-lane MIPI-CSI CMOS image sensor driver over
//! I2C (`0x1A`, 16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! Supports three standard Linux `imx708.c` operating modes: `1536x864` @ 120 FPS (2x2 binned
//! cropped), `2304x1296` @ 56 FPS (2x2 binned full-FOV), and full `4608x2592` @ 14.4 FPS, plus
//! optional HDR mode toggle (`0x0220`) and caller-supplied board PLL/PHY register tables via
//! [`Imx708::init_with_table`]. All exposure, VTS, frame-rate, and reciprocal analog-gain
//! (`1024 / (1024 - code)`) conversions use pure 32-bit chunked integer arithmetic with zero
//! floating-point codegen, zero `__udivdi3`, and zero steady-state heap allocations. Implements
//! [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, chip ID (`0x0016`/`0x0017` = `0x0708`), 595.2 MHz pixel clock, mode
//! window and HTS/VTS timings, 16-bit whole-line exposure (`0x0202`/`0x0203`, margin 48 lines),
//! 10-bit reciprocal analog gain (`0x0204`/`0x0205`, `112..=960`), orientation (`0x0101`),
//! grouped parameter hold (`0x0104`), and test pattern (`0x0600`/`0x0601`) are transcribed from
//! Linux v6.12 `drivers/media/i2c/imx708.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncCameraControl;
pub use lemnos_contract_camera_sensor::CameraControl;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of the Sony IMX708 (`0x1A`).
pub const DEFAULT_ADDRESS: u8 = 0x1A;

/// Expected 16-bit chip ID (`CHIP_ID_HI` `0x0016` = `0x07`, `CHIP_ID_LO` `0x0017` = `0x08`).
pub const CHIP_ID: u16 = 0x0708;

/// Full active pixel array width (4608).
pub const ARRAY_WIDTH: u16 = 4608;
/// Full active pixel array height (2592).
pub const ARRAY_HEIGHT: u16 = 2592;

/// Nominal pixel clock rate in Hz (Linux `imx708.c`: `IMX708_PIXEL_RATE = 595_200_000`).
pub const PIXEL_RATE_HZ: u32 = 595_200_000;

/// Maximum 16-bit vertical total size (`VTS`).
pub const VTS_MAX: u16 = 0xFFFF;
/// Minimum exposure in whole lines (`IMX708_EXPOSURE_MIN = 1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between `VTS` and maximum exposure (`IMX708_EXPOSURE_OFFSET = 48`).
pub const EXPOSURE_MARGIN: u16 = 48;

/// Minimum reciprocal analog gain code (Linux `imx708.c`: `IMX708_ANA_GAIN_MIN = 112`, ~1.12x).
pub const AGAIN_MIN: u16 = 112;
/// Maximum reciprocal analog gain code (Linux `imx708.c`: `IMX708_ANA_GAIN_MAX = 960`, 16.0x).
pub const AGAIN_MAX: u16 = 960;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// `IMAGE_ORIENTATION` (`0x0101`) horizontal mirror bit (`bit 0`).
const HFLIP_BIT: u8 = 0x01;
/// `IMAGE_ORIENTATION` (`0x0101`) vertical flip bit (`bit 1`).
const VFLIP_BIT: u8 = 0x02;

/// Sony IMX708 16-bit register map (Linux v6.12 `drivers/media/i2c/imx708.c`).
pub mod reg {
    /// Chip ID high byte (`0x07`).
    pub const CHIP_ID_HI: u16 = 0x0016;
    /// Chip ID low byte (`0x08`).
    pub const CHIP_ID_LO: u16 = 0x0017;
    /// Mode select (`0x00` = standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Image orientation (`bit 0` = hflip, `bit 1` = vflip).
    pub const IMAGE_ORIENTATION: u16 = 0x0101;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Grouped parameter hold (`0x01` = hold, `0x00` = release/apply).
    pub const GROUPED_PARAMETER_HOLD: u16 = 0x0104;
    /// CSI data format high byte (`0x0A0A` = RAW10).
    pub const CSI_DATA_FORMAT_HI: u16 = 0x0112;
    /// Coarse integration time high byte (whole lines, 16-bit BE).
    pub const EXPOSURE_HI: u16 = 0x0202;
    /// Analog gain high byte (`112..=960`, reciprocal `1024 / (1024 - code)`).
    pub const ANALOG_GAIN_HI: u16 = 0x0204;
    /// Digital gain high byte (`0x0100` = `1.0x`, Q8.8).
    pub const DIGITAL_GAIN_HI: u16 = 0x020E;
    /// Staggered HDR mode (`0x00` = linear off, `0x01` = HDR enabled).
    pub const HDR_MODE: u16 = 0x0220;
    /// Vertical total size (`FRAME_LENGTH_LINES`, VTS) high byte.
    pub const VTS_HI: u16 = 0x0340;
    /// Horizontal total size (`LINE_LENGTH_PCK`, HTS) high byte.
    pub const HTS_HI: u16 = 0x0342;
    /// Array X start address high byte.
    pub const X_ADDR_START_HI: u16 = 0x0344;
    /// Array Y start address high byte.
    pub const Y_ADDR_START_HI: u16 = 0x0346;
    /// Array X end address high byte.
    pub const X_ADDR_END_HI: u16 = 0x0348;
    /// Array Y end address high byte.
    pub const Y_ADDR_END_HI: u16 = 0x034A;
    /// Output width high byte.
    pub const X_OUTPUT_SIZE_HI: u16 = 0x034C;
    /// Output height high byte.
    pub const Y_OUTPUT_SIZE_HI: u16 = 0x034E;
    /// Test pattern select high byte (`0` off, `1` solid, `2` color bars, `3` fade, `4` PN9).
    pub const TEST_PATTERN_HI: u16 = 0x0600;
    /// Binning mode (`0x00` none, `0x01` binning enabled).
    pub const BINNING_MODE: u16 = 0x0900;
    /// Binning type (`0x11` 1x1, `0x22` 2x2).
    pub const BINNING_TYPE: u16 = 0x0901;
}

/// One 16-bit register / 8-bit value entry for caller-supplied initialization tables.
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

/// Built-in Sony IMX708 operating modes transcribed from Linux v6.12 `drivers/media/i2c/imx708.c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// `1536 x 864` @ 120.0 FPS (RAW10, 2x2 binned centered crop).
    Fast1536x864Fps120,
    /// `2304 x 1296` @ 56.0 FPS (RAW10, 2x2 binned full-FOV).
    #[default]
    Binned2304x1296Fps56,
    /// `4608 x 2592` @ 14.4 FPS (RAW10, full 11.9 MP native readout).
    Full4608x2592Fps14,
}

impl Mode {
    /// Returns the mode's window, binning, and pixel-clock timing metadata.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Fast1536x864Fps120 => ModeInfo {
                width: 1_536,
                height: 864,
                crop_x: 768,
                crop_y: 432,
                crop_w: 3_072,
                crop_h: 1_728,
                hts: 5_648,
                default_vts: 878,
                min_vts: 878,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binned_2x2: true,
            },
            Self::Binned2304x1296Fps56 => ModeInfo {
                width: 2_304,
                height: 1_296,
                crop_x: 0,
                crop_y: 0,
                crop_w: 4_608,
                crop_h: 2_592,
                hts: 7_504,
                default_vts: 1_416,
                min_vts: 1_416,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binned_2x2: true,
            },
            Self::Full4608x2592Fps14 => ModeInfo {
                width: 4_608,
                height: 2_592,
                crop_x: 0,
                crop_y: 0,
                crop_w: 4_608,
                crop_h: 2_592,
                hts: 15_648,
                default_vts: 2_649,
                min_vts: 2_649,
                pixel_rate_hz: PIXEL_RATE_HZ,
                binned_2x2: false,
            },
        }
    }
}

/// Active mode geometry and timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Sensor crop X origin.
    pub crop_x: u16,
    /// Sensor crop Y origin.
    pub crop_y: u16,
    /// Sensor crop width in array pixels.
    pub crop_w: u16,
    /// Sensor crop height in array lines.
    pub crop_h: u16,
    /// Horizontal total size (`LINE_LENGTH_PCK`) in pixel clocks.
    pub hts: u16,
    /// Default vertical total size (`FRAME_LENGTH_LINES`) in lines.
    pub default_vts: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// Whether 2x2 pixel binning is enabled.
    pub binned_2x2: bool,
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
            // 595_200_000 = 2048 * 3_125 * 93 -> exact 32-bit chunked division.
            div_u64_by_u16(div_u64_by_u16(rounded >> 11, 3_125), 93)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `1200` = `120.0 fps`) for `vts`.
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

/// Built-in test pattern modes (`reg::TEST_PATTERN_HI`, `0x0600`/`0x0601`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u16)]
pub enum TestPattern {
    /// Normal sensor readout.
    #[default]
    Disabled = 0,
    /// Solid constant color.
    SolidColor = 1,
    /// 100% full color bars.
    ColorBars = 2,
    /// Fade-to-gray color bars.
    FadeToGrayBars = 3,
    /// Pseudo-random PN9 pattern.
    Pn9 = 4,
}

/// Static sensor configuration for [`Imx708::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x1A` default).
    pub address: u8,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
    /// Enable staggered HDR mode (`0x0220`).
    pub hdr_enable: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            hflip: false,
            vflip: false,
            hdr_enable: false,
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
            hdr_enable: false,
        }
    }

    /// Sets initial horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }

    /// Enables or disables staggered HDR mode.
    pub const fn with_hdr(mut self, hdr_enable: bool) -> Self {
        self.hdr_enable = hdr_enable;
        self
    }
}

/// Converts a Q8.8 gain multiplier (`256` = `1.0x`, `512` = `2.0x`) into an IMX708 reciprocal
/// analog gain register code clamped to `[AGAIN_MIN, AGAIN_MAX]` (`112..=960`, where
/// `gain = 1024 / (1024 - code)`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u16 {
    if gain_q8 <= 288 {
        return AGAIN_MIN;
    }
    let g = gain_q8 as u32;
    let denom = (262_144u32 + (g >> 1)) / g;
    if denom >= 1_024 - (AGAIN_MIN as u32) {
        return AGAIN_MIN;
    }
    let code = (1_024 - denom) as u16;
    if code > AGAIN_MAX { AGAIN_MAX } else { code }
}

/// Converts an IMX708 reciprocal analog gain code (`112..=960`) back into a Q8.8 multiplier.
pub const fn gain_code_to_q8(code: u16) -> u16 {
    let clamped = if code < AGAIN_MIN {
        AGAIN_MIN
    } else if code > AGAIN_MAX {
        AGAIN_MAX
    } else {
        code
    };
    let denom = (1_024 - clamped) as u32;
    ((262_144u32 + (denom >> 1)) / denom) as u16
}

/// Generic Sony IMX708 11.9 MP MIPI-CSI camera driver.
#[derive(Debug)]
pub struct Imx708<I> {
    bus: I,
    config: SensorConfig,
    mode: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gain_code: u16,
    hflip: bool,
    vflip: bool,
    hdr_enabled: bool,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Imx708<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Binned2304x1296Fps56.info();
        Ok(Self {
            bus,
            config,
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts.saturating_sub(EXPOSURE_MARGIN),
            gain_code: AGAIN_MIN,
            hflip: config.hflip,
            vflip: config.vflip,
            hdr_enabled: config.hdr_enable,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x1A`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Binned2304x1296Fps56.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                hflip: false,
                vflip: false,
                hdr_enable: false,
            },
            mode,
            vts: mode.default_vts,
            exposure_lines: mode.default_vts - EXPOSURE_MARGIN,
            gain_code: AGAIN_MIN,
            hflip: false,
            vflip: false,
            hdr_enabled: false,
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

    /// Returns the current `VTS`.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the current exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current reciprocal `ANALOG_GAIN` code (`112..=960`).
    pub const fn gain_code(&self) -> u16 {
        self.gain_code
    }

    /// Returns whether staggered HDR mode is enabled.
    pub const fn hdr_enabled(&self) -> bool {
        self.hdr_enabled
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

    fn orientation_byte(&self) -> u8 {
        let mut v = 0u8;
        if self.hflip {
            v |= HFLIP_BIT;
        }
        if self.vflip {
            v |= VFLIP_BIT;
        }
        v
    }
}

impl<I: I2c> Imx708<I> {
    /// Reads the 16-bit product ID (`0x0016`/`0x0017`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x0708`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Triggers software reset (`0x0103 = 0x01`) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, programs window/crop/binning/HTS/VTS/HDR for `mode`, applies
    /// orientation & minimum gain, and leaves the sensor in standby.
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info();
        self.write_u16(reg::CSI_DATA_FORMAT_HI, 0x0A0A)?;
        self.write_u16(reg::X_ADDR_START_HI, info.crop_x)?;
        self.write_u16(reg::Y_ADDR_START_HI, info.crop_y)?;
        self.write_u16(reg::X_ADDR_END_HI, info.crop_x + info.crop_w - 1)?;
        self.write_u16(reg::Y_ADDR_END_HI, info.crop_y + info.crop_h - 1)?;
        self.write_u16(reg::X_OUTPUT_SIZE_HI, info.width)?;
        self.write_u16(reg::Y_OUTPUT_SIZE_HI, info.height)?;
        self.write_reg(reg::BINNING_MODE, if info.binned_2x2 { 0x01 } else { 0x00 })?;
        self.write_reg(reg::BINNING_TYPE, if info.binned_2x2 { 0x22 } else { 0x11 })?;
        self.write_u16(reg::HTS_HI, info.hts)?;
        self.write_u16(reg::VTS_HI, info.default_vts)?;
        self.write_reg(reg::HDR_MODE, if self.hdr_enabled { 0x01 } else { 0x00 })?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_code = AGAIN_MIN;
        self.write_u16(reg::EXPOSURE_HI, self.exposure_lines)?;
        self.write_u16(reg::ANALOG_GAIN_HI, self.gain_code)?;
        self.write_u16(reg::DIGITAL_GAIN_HI, 0x0100)?;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte())?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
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
        self.gain_code = AGAIN_MIN;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte())?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Enables or disables staggered HDR mode (`0x0220`).
    pub fn set_hdr_mode(&mut self, enable: bool) -> Result<()> {
        self.write_reg(reg::HDR_MODE, if enable { 0x01 } else { 0x00 })?;
        self.hdr_enabled = enable;
        Ok(())
    }

    /// Starts MIPI-CSI streaming (`MODE_SELECT = 0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming (`MODE_SELECT = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`), clamped to `[mode.min_vts, VTS_MAX]`.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode.min_vts, VTS_MAX);
        self.write_u16(reg::VTS_HI, clamped)?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_u16(reg::EXPOSURE_HI, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts `VTS` for target `fps_x10` (`Hz * 10`, e.g. `1200` = `120.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vts(target_vts)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets exposure in whole lines, clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_u16(reg::EXPOSURE_HI, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets raw reciprocal analog gain code (`112..=960`, clamped).
    pub fn set_gain_code(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16(reg::ANALOG_GAIN_HI, clamped)?;
        self.gain_code = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning the code written.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_gain_code(gain_q8_to_code(gain_q8))
    }

    /// Atomically updates exposure and analog gain using `GROUPED_PARAMETER_HOLD` (`0x0104`).
    pub fn set_exposure_and_gain_grouped(
        &mut self,
        lines: u16,
        gain_code: u16,
    ) -> Result<(u16, u16)> {
        let exp = self.clamped_exposure(lines);
        let gain = gain_code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_reg(reg::GROUPED_PARAMETER_HOLD, 0x01)?;
        self.write_u16(reg::EXPOSURE_HI, exp)?;
        self.write_u16(reg::ANALOG_GAIN_HI, gain)?;
        self.write_reg(reg::GROUPED_PARAMETER_HOLD, 0x00)?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Sets horizontal mirror (`IMAGE_ORIENTATION` bit 0).
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte())
    }

    /// Sets vertical flip (`IMAGE_ORIENTATION` bit 1).
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_byte())
    }

    /// Sets built-in test pattern (`TEST_PATTERN_HI`, `0x0600`/`0x0601`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16(reg::TEST_PATTERN_HI, pattern as u16)?;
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

    fn write_u16(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_register, hi)?;
        self.write_reg(hi_register + 1, lo)
    }
}

impl<I: I2c> CameraControl for Imx708<I> {
    fn stream_on(&mut self) -> Result<()> {
        Imx708::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Imx708::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Imx708::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Imx708::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Imx708::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Imx708::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Imx708::set_vflip(self, flip)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Imx708<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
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
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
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
        let info = mode.info();
        self.write_u16_async(reg::CSI_DATA_FORMAT_HI, 0x0A0A)
            .await?;
        self.write_u16_async(reg::X_ADDR_START_HI, info.crop_x)
            .await?;
        self.write_u16_async(reg::Y_ADDR_START_HI, info.crop_y)
            .await?;
        self.write_u16_async(reg::X_ADDR_END_HI, info.crop_x + info.crop_w - 1)
            .await?;
        self.write_u16_async(reg::Y_ADDR_END_HI, info.crop_y + info.crop_h - 1)
            .await?;
        self.write_u16_async(reg::X_OUTPUT_SIZE_HI, info.width)
            .await?;
        self.write_u16_async(reg::Y_OUTPUT_SIZE_HI, info.height)
            .await?;
        self.write_reg_async(reg::BINNING_MODE, if info.binned_2x2 { 0x01 } else { 0x00 })
            .await?;
        self.write_reg_async(reg::BINNING_TYPE, if info.binned_2x2 { 0x22 } else { 0x11 })
            .await?;
        self.write_u16_async(reg::HTS_HI, info.hts).await?;
        self.write_u16_async(reg::VTS_HI, info.default_vts).await?;
        self.write_reg_async(reg::HDR_MODE, if self.hdr_enabled { 0x01 } else { 0x00 })
            .await?;
        self.mode = info;
        self.vts = info.default_vts;
        self.exposure_lines = self.clamped_exposure(info.default_vts - EXPOSURE_MARGIN);
        self.gain_code = AGAIN_MIN;
        self.write_u16_async(reg::EXPOSURE_HI, self.exposure_lines)
            .await?;
        self.write_u16_async(reg::ANALOG_GAIN_HI, self.gain_code)
            .await?;
        self.write_u16_async(reg::DIGITAL_GAIN_HI, 0x0100).await?;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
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
        self.soft_reset_async(delay).await?;
        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vts = mode.default_vts;
        self.exposure_lines = self.clamped_exposure(self.vts.saturating_sub(EXPOSURE_MARGIN));
        self.gain_code = AGAIN_MIN;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_hdr_mode`](Self::set_hdr_mode).
    pub async fn set_hdr_mode_async(&mut self, enable: bool) -> Result<()> {
        self.write_reg_async(reg::HDR_MODE, if enable { 0x01 } else { 0x00 })
            .await?;
        self.hdr_enabled = enable;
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
        self.write_u16_async(reg::VTS_HI, clamped).await?;
        self.vts = clamped;
        if self.exposure_lines > clamped.saturating_sub(EXPOSURE_MARGIN) {
            let exp = self.clamped_exposure(self.exposure_lines);
            self.write_u16_async(reg::EXPOSURE_HI, exp).await?;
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
        self.write_u16_async(reg::EXPOSURE_HI, clamped).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_code`](Self::set_gain_code).
    pub async fn set_gain_code_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(AGAIN_MIN, AGAIN_MAX);
        self.write_u16_async(reg::ANALOG_GAIN_HI, clamped).await?;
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
        self.write_reg_async(reg::GROUPED_PARAMETER_HOLD, 0x01)
            .await?;
        self.write_u16_async(reg::EXPOSURE_HI, exp).await?;
        self.write_u16_async(reg::ANALOG_GAIN_HI, gain).await?;
        self.write_reg_async(reg::GROUPED_PARAMETER_HOLD, 0x00)
            .await?;
        self.exposure_lines = exp;
        self.gain_code = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_byte())
            .await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_u16_async(reg::TEST_PATTERN_HI, pattern as u16)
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

    async fn write_u16_async(&mut self, hi_register: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_register, hi).await?;
        self.write_reg_async(hi_register + 1, lo).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Imx708<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Imx708::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Imx708::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Imx708::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Imx708::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Imx708::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Imx708::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Imx708::set_vflip_async(self, flip).await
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
    fn mode_fps_exposure_and_reciprocal_gain_are_exact_integer() {
        let fast = Mode::Fast1536x864Fps120.info();
        assert_eq!(fast.max_fps_x10(), 1_200); // 120.0 fps
        assert_eq!(fast.vts_for_fps_x10(600), Some(1_756));
        assert_eq!(fast.frame_rate_hz_x10(1_756), 600);
        assert_eq!(fast.vts_for_fps_x10(0), None);

        let bin = Mode::Binned2304x1296Fps56.info();
        assert_eq!(bin.max_fps_x10(), 560); // 56.0 fps

        let full = Mode::Full4608x2592Fps14.info();
        assert_eq!(full.max_fps_x10(), 144); // 14.4 fps

        // 1536x864: 1 line = 5648 / 595.2 MHz = 9.4892 us; 200 lines = 1898 us
        assert_eq!(fast.lines_to_exposure_us(200), 1_898);
        assert_eq!(fast.exposure_us_to_lines(1_898), 200);

        // Reciprocal gain law: gain = 1024 / (1024 - code), clamped to [112, 960]
        assert_eq!(gain_q8_to_code(256), AGAIN_MIN);
        assert_eq!(gain_q8_to_code(512), 512); // 2.0x
        assert_eq!(gain_q8_to_code(1_024), 768); // 4.0x
        assert_eq!(gain_q8_to_code(2_048), 896); // 8.0x
        assert_eq!(gain_q8_to_code(4_096), 960); // 16.0x (AGAIN_MAX)
        assert_eq!(gain_q8_to_code(u16::MAX), AGAIN_MAX);
        assert_eq!(gain_code_to_q8(512), 512);
        assert_eq!(gain_code_to_q8(960), 4_096);
    }
}
