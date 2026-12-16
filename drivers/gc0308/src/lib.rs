//! `#![no_std]` driver for the GalaxyCore GC0308 VGA DVP CMOS image sensor.
//!
//! Register map (`0x00` chip ID `0x9B`, `0xFE` page select / software reset, `0x03`/`0x04` manual
//! 12-bit exposure, `0x50` global gain, `0x14` mirror/flip, `0x24` pixel format, `0x25` DVP pad
//! enable, `0x4C` color bar test pattern, and `0x54` subsampling) follows the GalaxyCore GC0308
//! datasheet.
//!
//! Status: `untested on board` (verified with a stateful paged I2C mock and RV32IMC LTO audit).

#![no_std]
#![forbid(unsafe_code)]

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::{
    AsyncBudgetCappedExposure, AsyncCameraControl, AsyncFrameRateVtsControl,
};
pub use lemnos_contract_camera_sensor::{
    BudgetCappedExposure, CameraControl, FrameRateVtsControl, MipiTimingError, MipiTimingMetrics,
    MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};
use lemnos_core::{Result, Status};
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::{Error as I2cError, ErrorKind as I2cErrorKind, I2c};

/// Default 7-bit I2C slave address of the GC0308 (`0x21`; 8-bit write `0x42`).
pub const DEFAULT_ADDR: u8 = 0x21;

/// Expected chip ID byte read from register `0x00` on Page 0 (`0x9B`).
pub const CHIP_ID: u8 = 0x9B;

/// Native VGA width in pixels.
pub const FULL_WIDTH: u16 = 640;

/// Native VGA height in lines.
pub const FULL_HEIGHT: u16 = 480;

/// Minimum manual exposure in whole sensor lines.
pub const MIN_EXPOSURE_LINES: u16 = 1;

/// Maximum 12-bit manual exposure register value (`0x0FFF`).
pub const MAX_EXPOSURE_REG: u16 = 0x0FFF;

/// Hardware exposure margin below vertical total lines (`max_exposure = vts - EXPOSURE_MARGIN`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Unity global gain code (`0x10` = `1.0x` in Q4 format).
pub const GAIN_CODE_UNITY: u8 = 0x10;

/// Maximum 6-bit global gain code (`0x3F` = `~3.94x` in Q4 format).
pub const GAIN_CODE_MAX: u8 = 0x3F;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Maximum 12-bit vertical blanking value.
const MAX_VB: u16 = 0x0FFF;

/// Minimum vertical blanking margin in lines.
const MIN_VB: u16 = 16;

/// Register bank page selected via register `0xFE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Page {
    /// Page 0: timing, subsampling, output format, manual exposure/gain, DVP pads.
    P0 = 0,
    /// Page 1: ISP/AWB/gamma tuning registers.
    P1 = 1,
}

/// GC0308 8-bit register addresses (Page 0 unless noted).
pub mod reg {
    /// Chip ID register (`0x9B`, Page 0).
    pub const CHIP_ID: u8 = 0x00;
    /// Horizontal blanking low 8 bits.
    pub const HB: u8 = 0x01;
    /// Vertical blanking low 8 bits.
    pub const VB: u8 = 0x02;
    /// Manual 12-bit exposure high byte (`[3:0]`).
    pub const EXPOSURE_H: u8 = 0x03;
    /// Manual 12-bit exposure low byte (`[7:0]`).
    pub const EXPOSURE_L: u8 = 0x04;
    /// Row start high byte.
    pub const ROW_START_H: u8 = 0x05;
    /// Row start low byte.
    pub const ROW_START_L: u8 = 0x06;
    /// Column start high byte.
    pub const COL_START_H: u8 = 0x07;
    /// Column start low byte.
    pub const COL_START_L: u8 = 0x08;
    /// Capture window height high byte.
    pub const WIN_HEIGHT_H: u8 = 0x09;
    /// Capture window height low byte.
    pub const WIN_HEIGHT_L: u8 = 0x0A;
    /// Capture window width high byte.
    pub const WIN_WIDTH_H: u8 = 0x0B;
    /// Capture window width low byte.
    pub const WIN_WIDTH_L: u8 = 0x0C;
    /// High nibble packing for blanking (`[7:4]` = `VB[11:8]`, `[3:0]` = `HB[11:8]`).
    pub const HB_VB_HIGH: u8 = 0x0F;
    /// CISCTL mode 1 (`bit 0` = HFLIP, `bit 1` = VFLIP, base `0x10`).
    pub const CISCTL_MODE1: u8 = 0x14;
    /// Output pixel format (`0xA0` UYVY, `0xA2` YUYV, `0xA6` RGB565).
    pub const OUTPUT_FORMAT: u8 = 0x24;
    /// DVP pad output enable (`0x0F` = active, `0x00` = standby).
    pub const OUTPUT_EN: u8 = 0x25;
    /// Debug mode (`bit 0` = color bar test pattern).
    pub const DEBUG_MODE: u8 = 0x4C;
    /// Global analog/digital gain (`0x10..=0x3F`, `0x10` = `1.0x`).
    pub const GLOBAL_GAIN: u8 = 0x50;
    /// Subsampling ratio (`0x00` VGA 1:1, `0x11` QVGA 2:2, `0x33` QQVGA 4:4).
    pub const SUBSAMPLE_MODE: u8 = 0x54;
    /// AEC enable (`0x00` = manual exposure/gain, `0x80` = AEC enabled).
    pub const AEC_EN: u8 = 0xD2;
    /// Page select (`[0]`) and software reset (`bit 7 = 0x80`). Common across pages.
    pub const PAGE_SELECT: u8 = 0xFE;
}

/// GC0308 control register bit masks.
pub mod bits {
    /// `PAGE_SELECT`: Software reset command (`0x80`).
    pub const SOFT_RESET: u8 = 0x80;
    /// `CISCTL_MODE1`: Base normal orientation value.
    pub const CISCTL_BASE: u8 = 0x10;
    /// `CISCTL_MODE1`: Horizontal mirror enable.
    pub const CISCTL_HFLIP: u8 = 0x01;
    /// `CISCTL_MODE1`: Vertical flip enable.
    pub const CISCTL_VFLIP: u8 = 0x02;
    /// `OUTPUT_EN`: Enable DVP sync and data pads.
    pub const DVP_OUT_ON: u8 = 0x0F;
    /// `OUTPUT_EN`: Tri-state / standby DVP pads.
    pub const DVP_OUT_OFF: u8 = 0x00;
    /// `DEBUG_MODE`: Color bar test pattern enable.
    pub const DEBUG_COLORBAR: u8 = 0x01;
}

/// Supported GC0308 output pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 16-bit YUV 4:2:2 `UYVY` (`0xA0`).
    Uyvy,
    /// 16-bit YUV 4:2:2 `YUYV` (`0xA2`).
    Yuyv,
    /// 16-bit `RGB565` (`0xA6`).
    Rgb565,
}

impl PixelFormat {
    /// Returns the `OUTPUT_FORMAT` (`0x24`) register value.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Uyvy => 0xA0,
            Self::Yuyv => 0xA2,
            Self::Rgb565 => 0xA6,
        }
    }
}

/// Resolution presets supported by the GC0308 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `160 x 120` QQVGA (4x4 subsampled, nominal 30 fps).
    Qqvga160x120,
    /// `320 x 240` QVGA (2x2 subsampled, nominal 30 fps).
    Qvga320x240,
    /// `640 x 480` VGA (full 1:1 frame, nominal 30 fps).
    Vga640x480,
}

/// Static window and timing parameters for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Output width in pixels.
    pub width: u16,
    /// Output height in lines.
    pub height: u16,
    /// Horizontal blanking (`HB`, 12-bit).
    pub hb: u16,
    /// Default vertical blanking (`VB`, 12-bit).
    pub vb_default: u16,
    /// Default total vertical lines (`VTS = 488 + vb + 8`).
    pub vts_default: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`300` = `30.0 fps`).
    pub nominal_fps_x10: u32,
    /// `SUBSAMPLE_MODE` (`0x54`) register byte.
    pub subsample: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` to whole sensor lines clamped to `[1, vts - EXPOSURE_MARGIN]`.
    pub const fn exposure_us_to_lines(self, exposure_us: u32, vts: u16) -> u16 {
        let clamped_us = if exposure_us > 1_000_000 {
            1_000_000
        } else {
            exposure_us
        };
        let num = clamped_us * 10 + (self.line_time_100ns / 2);
        let lines = num / self.line_time_100ns;
        let max_vts = if vts > EXPOSURE_MARGIN {
            vts - EXPOSURE_MARGIN
        } else {
            MIN_EXPOSURE_LINES
        };
        let max_lines = if max_vts > MAX_EXPOSURE_REG {
            MAX_EXPOSURE_REG
        } else {
            max_vts
        };
        if lines < MIN_EXPOSURE_LINES as u32 {
            MIN_EXPOSURE_LINES
        } else if lines > max_lines as u32 {
            max_lines
        } else {
            lines as u16
        }
    }

    /// Converts whole sensor `lines` to exposure time in microseconds.
    pub const fn lines_to_exposure_us(self, lines: u16) -> u32 {
        ((lines as u32) * self.line_time_100ns + 5) / 10
    }

    /// Pure-integer frame period in microseconds for a given vertical total size `vts`.
    pub const fn frame_period_us(self, vts: u16) -> u32 {
        self.lines_to_exposure_us(vts)
    }

    /// Returns `(min_vts, max_vts)` valid for this mode based on `MIN_VB..=MAX_VB`.
    pub const fn vts_limits(self) -> (u16, u16) {
        let base_rows = self.vts_default.saturating_sub(self.vb_default);
        (
            base_rows.saturating_add(MIN_VB),
            base_rows.saturating_add(MAX_VB),
        )
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to [`Self::vts_limits`].
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let (min_vts, max_vts) = self.vts_limits();
        if self.line_time_100ns == 0 {
            return min_vts;
        }
        let clamped_us = if target_period_us > 100_000_000 {
            100_000_000
        } else {
            target_period_us
        };
        let num = clamped_us
            .saturating_mul(10)
            .saturating_add(self.line_time_100ns / 2);
        let lines = num / self.line_time_100ns;
        if lines < min_vts as u32 {
            min_vts
        } else if lines > max_vts as u32 {
            max_vts
        } else {
            lines as u16
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `MAX_EXPOSURE_REG`.
    ///
    /// Guarantees the returned line count is in `MIN_EXPOSURE_LINES..=min(vts - 4, MAX_EXPOSURE_REG)`
    /// and never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_capped = if hw_sub > MAX_EXPOSURE_REG {
            MAX_EXPOSURE_REG
        } else {
            hw_sub
        };
        let hw_max = if hw_capped < MIN_EXPOSURE_LINES {
            MIN_EXPOSURE_LINES
        } else {
            hw_capped
        };
        let frame_us = self.frame_period_us(vts);
        let budget_us = frame_us.saturating_sub(vblank_guard_us);
        let capped_us = if desired_us < budget_us {
            desired_us
        } else {
            budget_us
        };
        let mut lines = self.exposure_us_to_lines(capped_us, vts);
        if lines > hw_max {
            lines = hw_max;
        }
        while lines > MIN_EXPOSURE_LINES && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < MIN_EXPOSURE_LINES {
            MIN_EXPOSURE_LINES
        } else {
            lines
        }
    }

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us`,
    /// the hardware `VTS - EXPOSURE_MARGIN` margin, and `MAX_EXPOSURE_REG`.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

const _: () = {
    let vga = Mode::Vga640x480.info();
    assert!(vga.frame_period_us(vga.vts_default) == 33_317);
    assert!(vga.budget_capped_exposure_lines(vga.vts_default, u32::MAX, 0) == 524);
    assert!(vga.max_exposure_us(vga.vts_default, 0) == 33_064);
    assert!(vga.max_exposure_us(vga.vts_default, 2_000) <= 31_317);
    assert!(
        vga.budget_capped_exposure_lines(vga.vts_default, 10_000, u32::MAX) == MIN_EXPOSURE_LINES
    );

    let qvga = Mode::Qvga320x240.info();
    assert!(qvga.frame_period_us(qvga.vts_default) == 33_317);
    let qqvga = Mode::Qqvga160x120.info();
    assert!(qqvga.frame_period_us(qqvga.vts_default) == 33_317);
};

impl Mode {
    /// Returns static window and timing descriptors for `self`.
    pub const fn info(self) -> ModeInfo {
        let (width, height, subsample) = match self {
            Self::Qqvga160x120 => (160, 120, 0x33),
            Self::Qvga320x240 => (320, 240, 0x11),
            Self::Vga640x480 => (640, 480, 0x00),
        };
        ModeInfo {
            width,
            height,
            hb: 0x00E0,
            vb_default: 0x0020,
            vts_default: 528,
            line_time_100ns: 631, // 528 * 63.1 us = 33.32 ms (~30.0 fps)
            nominal_fps_x10: 300,
            subsample,
        }
    }
}

/// Converts a Q8.8 fixed-point gain multiplier (`256` = `1.0x`) to the GC0308 Q4 global gain code.
pub const fn gain_q8_to_code(gain_q8: u16) -> u8 {
    let scaled = gain_q8 >> 4;
    if scaled < GAIN_CODE_UNITY as u16 {
        GAIN_CODE_UNITY
    } else if scaled > GAIN_CODE_MAX as u16 {
        GAIN_CODE_MAX
    } else {
        scaled as u8
    }
}

/// Converts a GC0308 Q4 global gain code (`0x10` = `1.0x`) back to a Q8.8 gain multiplier.
pub const fn code_to_gain_q8(code: u8) -> u16 {
    ((code & GAIN_CODE_MAX) as u16) << 4
}

/// Configuration parameters for [`Gc0308::init`] / [`Gc0308::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Resolution preset (`QQVGA`, `QVGA`, or `VGA`).
    pub mode: Mode,
    /// Output pixel format (`UYVY`, `YUYV`, or `RGB565`).
    pub format: PixelFormat,
    /// Enable horizontal mirror.
    pub hflip: bool,
    /// Enable vertical flip.
    pub vflip: bool,
    /// Enable internal color bar test pattern.
    pub colorbar: bool,
}

impl SensorConfig {
    /// Default configuration: `VGA 640x480`, `RGB565`, normal orientation, no colorbar.
    pub const fn new() -> Self {
        Self {
            mode: Mode::Vga640x480,
            format: PixelFormat::Rgb565,
            hflip: false,
            vflip: false,
            colorbar: false,
        }
    }
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// GalaxyCore GC0308 VGA DVP CMOS camera sensor driver.
#[derive(Debug)]
pub struct Gc0308<I> {
    i2c: I,
    addr: u8,
    configured: bool,
    current_page: Option<Page>,
    mode: Mode,
    format: PixelFormat,
    vts: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
}

impl<I> Gc0308<I> {
    /// Wraps an I2C bus using the default GC0308 address (`0x21`) without bus I/O.
    pub const fn with_default_address(i2c: I) -> Self {
        Self::new(i2c, DEFAULT_ADDR)
    }

    /// Wraps an I2C bus using a custom 7-bit address without bus I/O.
    pub const fn new(i2c: I, addr: u8) -> Self {
        let default_mode = Mode::Vga640x480;
        Self {
            i2c,
            addr,
            configured: false,
            current_page: None,
            mode: default_mode,
            format: PixelFormat::Rgb565,
            vts: default_mode.info().vts_default,
            hflip: false,
            vflip: false,
            streaming: false,
        }
    }

    /// Returns the active 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.addr
    }

    /// Returns the active resolution mode.
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// Returns the active output pixel format.
    pub const fn format(&self) -> PixelFormat {
        self.format
    }

    /// Returns `true` when DVP streaming is enabled.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active vertical total line count (`VTS`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.info().frame_period_us(self.vts)
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `MAX_EXPOSURE_REG`.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.info().max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Releases the underlying I2C bus handle.
    pub fn free(self) -> I {
        self.i2c
    }

    const fn cisctl_mode1_value(&self) -> u8 {
        let mut val = bits::CISCTL_BASE;
        if self.hflip {
            val |= bits::CISCTL_HFLIP;
        }
        if self.vflip {
            val |= bits::CISCTL_VFLIP;
        }
        val
    }

    fn compute_vb_for_fps(&self, fps_x10: u32) -> Result<(u16, u16, u32)> {
        if fps_x10 == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let info = self.mode.info();
        let target_period_100ns = 100_000_000u32 / fps_x10;
        let raw_vts = target_period_100ns / info.line_time_100ns;
        let base_rows = info.vts_default.saturating_sub(info.vb_default);
        let min_vts = base_rows.saturating_add(MIN_VB);
        let max_vts = base_rows.saturating_add(MAX_VB);
        let vts = if raw_vts < min_vts as u32 {
            min_vts
        } else if raw_vts > max_vts as u32 {
            max_vts
        } else {
            raw_vts as u16
        };
        let vb = vts.saturating_sub(base_rows);
        let achieved_period = (vts as u32).saturating_mul(info.line_time_100ns);
        let achieved_fps_x10 = 100_000_000u32.checked_div(achieved_period).unwrap_or(0);
        Ok((vts, vb, achieved_fps_x10))
    }
}

impl<I> SensorTimingInfo for Gc0308<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let info = self.mode.info();
        // 24 MHz XCLK / 2 = 12 MHz pixel clock, HTS = 757 -> 63.1 us/line (~30.0 fps at VTS = 528).
        SensorClockProfile {
            xclk_hz: 24_000_000,
            pll_mult: 1,
            pll_prediv: 1,
            pll_sysdiv: 2,
            hts: 757,
            vts: self.vts,
            active_height: info.height,
            bpp: 16,
            lanes: 1,
        }
    }
}

fn i2c_status<E: I2cError>(err: E) -> Status {
    match err.kind() {
        I2cErrorKind::NoAcknowledge(_) => Status::NO_DEVICE,
        I2cErrorKind::ArbitrationLoss | I2cErrorKind::Bus => Status::IO,
        I2cErrorKind::Overrun => Status::BUSY,
        _ => Status::IO,
    }
}

impl<I: I2c> Gc0308<I> {
    /// Selects register page (`Page::P0` or `Page::P1`) via `0xFE`.
    pub fn select_page(&mut self, page: Page) -> Result<()> {
        if self.current_page == Some(page) {
            return Ok(());
        }
        self.write_raw(reg::PAGE_SELECT, page as u8)?;
        self.current_page = Some(page);
        Ok(())
    }

    /// Reads the 8-bit chip identifier (`0x00` on Page 0).
    pub fn read_chip_id(&mut self) -> Result<u8> {
        self.select_page(Page::P0)?;
        self.read_raw(reg::CHIP_ID)
    }

    /// Probes the sensor and verifies `CHIP_ID == 0x9B`.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues a software reset via `0xFE = 0x80` and waits for sensor recovery.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_raw(reg::PAGE_SELECT, bits::SOFT_RESET)?;
        self.configured = false;
        self.current_page = Some(Page::P0);
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes, soft-resets, configures mode, format, manual exposure, flips, and colorbar.
    pub fn init<D: DelayNs>(&mut self, config: &SensorConfig, delay: &mut D) -> Result<u8> {
        let id = self.probe()?;
        self.soft_reset(delay)?;

        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.configure_mode(config.mode, config.format)?;
        self.set_manual_exposure_mode()?;
        self.set_colorbar(config.colorbar)?;
        self.stream_off()?;
        Ok(id)
    }

    /// Configures capture window, blanking, subsampling, flips, and output pixel format.
    pub fn configure_mode(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.select_page(Page::P0)?;

        self.write_blanking(info.hb, info.vb_default)?;
        self.write_u16_be(reg::ROW_START_H, reg::ROW_START_L, 0)?;
        self.write_u16_be(reg::COL_START_H, reg::COL_START_L, 0)?;
        self.write_u16_be(reg::WIN_HEIGHT_H, reg::WIN_HEIGHT_L, FULL_HEIGHT + 8)?;
        self.write_u16_be(reg::WIN_WIDTH_H, reg::WIN_WIDTH_L, FULL_WIDTH + 8)?;

        self.write_raw(reg::CISCTL_MODE1, self.cisctl_mode1_value())?;
        self.write_raw(reg::SUBSAMPLE_MODE, info.subsample)?;
        self.write_raw(reg::OUTPUT_FORMAT, format.reg_value())?;

        self.configured = true;
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;
        Ok(())
    }

    /// Disables internal AEC (`0xD2 = 0x00`) so manual exposure and gain writes take effect.
    pub fn set_manual_exposure_mode(&mut self) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(reg::AEC_EN, 0x00)
    }

    /// Enables or disables the internal color bar test pattern (`0x4C.bit0`).
    pub fn set_colorbar(&mut self, enable: bool) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(
            reg::DEBUG_MODE,
            if enable { bits::DEBUG_COLORBAR } else { 0 },
        )
    }

    /// Sets 12-bit manual exposure in whole lines, clamped to `[1, min(vts - EXPOSURE_MARGIN, MAX_EXPOSURE_REG)]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_REG);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        let [hi, lo] = (clamped & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page(Page::P0)?;
        self.write_raw(reg::EXPOSURE_H, hi)?;
        self.write_raw(reg::EXPOSURE_L, lo)?;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `MAX_EXPOSURE_REG`.
    /// Returns written lines.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines =
            self.mode
                .info()
                .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Reads the live 12-bit manual exposure line count (`0x03:0x04`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        let hi = self.read_raw(reg::EXPOSURE_H)? & 0x0F;
        let lo = self.read_raw(reg::EXPOSURE_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the live manual exposure converted to microseconds.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines()?))
    }

    /// Reads the live global gain register (`0x50`) converted to Q8.8 multiplier.
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        Ok(code_to_gain_q8(self.read_raw(reg::GLOBAL_GAIN)?))
    }

    /// Reads the live `(hflip, vflip)` flags from `0x14`.
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        self.select_page(Page::P0)?;
        let val = self.read_raw(reg::CISCTL_MODE1)?;
        Ok((
            (val & bits::CISCTL_HFLIP) != 0,
            (val & bits::CISCTL_VFLIP) != 0,
        ))
    }

    /// Reads one 8-bit register on `page`.
    pub fn read_page_reg(&mut self, page: Page, addr: u8) -> Result<u8> {
        self.select_page(page)?;
        self.read_raw(addr)
    }

    /// Writes one 8-bit register on `page`.
    pub fn write_page_reg(&mut self, page: Page, addr: u8, value: u8) -> Result<()> {
        self.select_page(page)?;
        self.write_raw(addr, value)
    }

    fn write_blanking(&mut self, hb: u16, vb: u16) -> Result<()> {
        self.write_raw(reg::HB, (hb & 0xFF) as u8)?;
        self.write_raw(reg::VB, (vb & 0xFF) as u8)?;
        let high = ((((vb >> 8) & 0x0F) << 4) | ((hb >> 8) & 0x0F)) as u8;
        self.write_raw(reg::HB_VB_HIGH, high)
    }

    fn read_raw(&mut self, addr: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &[addr], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    fn write_raw(&mut self, addr: u8, value: u8) -> Result<()> {
        self.i2c
            .write(self.addr, &[addr, value])
            .map_err(i2c_status)
    }

    fn write_u16_be(&mut self, hi_reg: u8, lo_reg: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_raw(hi_reg, hi)?;
        self.write_raw(lo_reg, lo)
    }
}

impl<I: I2c> CameraControl for Gc0308<I> {
    fn stream_on(&mut self) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(reg::OUTPUT_EN, bits::DVP_OUT_ON)?;
        self.streaming = true;
        Ok(())
    }

    fn stream_off(&mut self) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(reg::OUTPUT_EN, bits::DVP_OUT_OFF)?;
        self.streaming = false;
        Ok(())
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let [hi, lo] = (lines & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page(Page::P0)?;
        self.write_raw(reg::EXPOSURE_H, hi)?;
        self.write_raw(reg::EXPOSURE_L, lo)?;
        Ok(lines as u32)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        self.select_page(Page::P0)?;
        self.write_raw(reg::GLOBAL_GAIN, code)?;
        Ok(code as u16)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, vb, achieved) = self.compute_vb_for_fps(fps_x10)?;
        let hb = self.mode.info().hb;
        self.select_page(Page::P0)?;
        self.write_blanking(hb, vb)?;
        self.vts = vts;
        Ok(achieved)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        let val = self.cisctl_mode1_value();
        self.select_page(Page::P0)?;
        self.write_raw(reg::CISCTL_MODE1, val)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        let val = self.cisctl_mode1_value();
        self.select_page(Page::P0)?;
        self.write_raw(reg::CISCTL_MODE1, val)
    }
}

impl<I: I2c> BudgetCappedExposure for Gc0308<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc0308::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc0308::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc0308::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Gc0308<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Gc0308::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let info = self.mode.info();
        let (min_vts, max_vts) = info.vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        let base_rows = info.vts_default.saturating_sub(info.vb_default);
        let vb = applied.saturating_sub(base_rows);
        self.select_page(Page::P0)?;
        self.write_blanking(info.hb, vb)?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Gc0308<I> {
    /// Async twin of [`Gc0308::select_page`].
    pub async fn select_page_async(&mut self, page: Page) -> Result<()> {
        if self.current_page == Some(page) {
            return Ok(());
        }
        self.write_raw_async(reg::PAGE_SELECT, page as u8).await?;
        self.current_page = Some(page);
        Ok(())
    }

    /// Async twin of [`Gc0308::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<u8> {
        self.select_page_async(Page::P0).await?;
        self.read_raw_async(reg::CHIP_ID).await
    }

    /// Async twin of [`Gc0308::probe`].
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Gc0308::soft_reset`].
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_raw_async(reg::PAGE_SELECT, bits::SOFT_RESET)
            .await?;
        self.configured = false;
        self.current_page = Some(Page::P0);
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`Gc0308::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &SensorConfig,
        delay: &mut D,
    ) -> Result<u8> {
        let id = self.probe_async().await?;
        self.soft_reset_async(delay).await?;

        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.configure_mode_async(config.mode, config.format)
            .await?;
        self.set_manual_exposure_mode_async().await?;
        self.set_colorbar_async(config.colorbar).await?;
        self.stream_off_async().await?;
        Ok(id)
    }

    /// Async twin of [`Gc0308::configure_mode`].
    pub async fn configure_mode_async(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.select_page_async(Page::P0).await?;

        self.write_blanking_async(info.hb, info.vb_default).await?;
        self.write_u16_be_async(reg::ROW_START_H, reg::ROW_START_L, 0)
            .await?;
        self.write_u16_be_async(reg::COL_START_H, reg::COL_START_L, 0)
            .await?;
        self.write_u16_be_async(reg::WIN_HEIGHT_H, reg::WIN_HEIGHT_L, FULL_HEIGHT + 8)
            .await?;
        self.write_u16_be_async(reg::WIN_WIDTH_H, reg::WIN_WIDTH_L, FULL_WIDTH + 8)
            .await?;

        self.write_raw_async(reg::CISCTL_MODE1, self.cisctl_mode1_value())
            .await?;
        self.write_raw_async(reg::SUBSAMPLE_MODE, info.subsample)
            .await?;
        self.write_raw_async(reg::OUTPUT_FORMAT, format.reg_value())
            .await?;

        self.configured = true;
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;
        Ok(())
    }

    /// Async twin of [`Gc0308::set_manual_exposure_mode`].
    pub async fn set_manual_exposure_mode_async(&mut self) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::AEC_EN, 0x00).await
    }

    /// Async twin of [`Gc0308::set_colorbar`].
    pub async fn set_colorbar_async(&mut self, enable: bool) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(
            reg::DEBUG_MODE,
            if enable { bits::DEBUG_COLORBAR } else { 0 },
        )
        .await
    }

    /// Async twin of [`Gc0308::set_exposure_lines`].
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_REG);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        let [hi, lo] = (clamped & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::EXPOSURE_H, hi).await?;
        self.write_raw_async(reg::EXPOSURE_L, lo).await?;
        Ok(clamped)
    }

    /// Async twin of [`Gc0308::set_budget_capped_exposure_us`].
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines =
            self.mode
                .info()
                .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`Gc0308::read_exposure_lines`].
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        let hi = self.read_raw_async(reg::EXPOSURE_H).await? & 0x0F;
        let lo = self.read_raw_async(reg::EXPOSURE_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Gc0308::read_exposure_us`].
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines_async().await?))
    }

    /// Async twin of [`Gc0308::read_gain_q8`].
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        Ok(code_to_gain_q8(
            self.read_raw_async(reg::GLOBAL_GAIN).await?,
        ))
    }

    /// Async twin of [`Gc0308::read_flips`].
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        self.select_page_async(Page::P0).await?;
        let val = self.read_raw_async(reg::CISCTL_MODE1).await?;
        Ok((
            (val & bits::CISCTL_HFLIP) != 0,
            (val & bits::CISCTL_VFLIP) != 0,
        ))
    }

    async fn write_blanking_async(&mut self, hb: u16, vb: u16) -> Result<()> {
        self.write_raw_async(reg::HB, (hb & 0xFF) as u8).await?;
        self.write_raw_async(reg::VB, (vb & 0xFF) as u8).await?;
        let high = ((((vb >> 8) & 0x0F) << 4) | ((hb >> 8) & 0x0F)) as u8;
        self.write_raw_async(reg::HB_VB_HIGH, high).await
    }

    async fn read_raw_async(&mut self, addr: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &[addr], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    async fn write_raw_async(&mut self, addr: u8, value: u8) -> Result<()> {
        self.i2c
            .write(self.addr, &[addr, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_u16_be_async(&mut self, hi_reg: u8, lo_reg: u8, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_raw_async(hi_reg, hi).await?;
        self.write_raw_async(lo_reg, lo).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Gc0308<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::OUTPUT_EN, bits::DVP_OUT_ON)
            .await?;
        self.streaming = true;
        Ok(())
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::OUTPUT_EN, bits::DVP_OUT_OFF)
            .await?;
        self.streaming = false;
        Ok(())
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let [hi, lo] = (lines & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::EXPOSURE_H, hi).await?;
        self.write_raw_async(reg::EXPOSURE_L, lo).await?;
        Ok(lines as u32)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::GLOBAL_GAIN, code).await?;
        Ok(code as u16)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, vb, achieved) = self.compute_vb_for_fps(fps_x10)?;
        let hb = self.mode.info().hb;
        self.select_page_async(Page::P0).await?;
        self.write_blanking_async(hb, vb).await?;
        self.vts = vts;
        Ok(achieved)
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        let val = self.cisctl_mode1_value();
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::CISCTL_MODE1, val).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        let val = self.cisctl_mode1_value();
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::CISCTL_MODE1, val).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Gc0308<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc0308::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc0308::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc0308::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Gc0308<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Gc0308::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let info = self.mode.info();
        let (min_vts, max_vts) = info.vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        let base_rows = info.vts_default.saturating_sub(info.vb_default);
        let vb = applied.saturating_sub(base_rows);
        self.select_page_async(Page::P0).await?;
        self.write_blanking_async(info.hb, vb).await?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes() {
        for mode in [Mode::Qqvga160x120, Mode::Qvga320x240, Mode::Vga640x480] {
            let info = mode.info();
            let vts = info.vts_default;
            let period_us = info.frame_period_us(vts);
            assert_eq!(period_us, 33_317);

            let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
            assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
            assert_eq!(
                info.max_exposure_us(vts, 0),
                info.lines_to_exposure_us(lines_0)
            );

            let guard_us = 2_000;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 60_000, guard_us);
            let actual_us = info.lines_to_exposure_us(lines_guarded);
            assert!(actual_us <= period_us - guard_us);
            assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

            let small_lines = info.budget_capped_exposure_lines(vts, 8_000, guard_us);
            assert_eq!(small_lines, info.exposure_us_to_lines(8_000, vts));

            assert_eq!(
                info.budget_capped_exposure_lines(vts, 10_000, period_us + 500),
                MIN_EXPOSURE_LINES
            );
            assert_eq!(
                info.budget_capped_exposure_lines(2, 10_000, 0),
                MIN_EXPOSURE_LINES
            );
        }
    }
}
