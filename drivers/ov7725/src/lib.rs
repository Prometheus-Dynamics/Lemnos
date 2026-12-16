//! `#![no_std]` driver for the OmniVision OV7725 VGA 60 FPS DVP CMOS image sensor.
//!
//! Register map (`0x0A`/`0x0B` chip ID `0x7721`, `0x09` `COM2` standby/stream, `0x0C` `COM3`
//! HFLIP/VFLIP/YUV byte order, `0x12` `COM7` reset/resolution/format, `0x13` `COM8` AEC/AGC
//! manual/auto, `0x08`/`0x10` 16-bit exposure, `0x00` split binary+fractional gain, `0x33`/`0x34`
//! dummy lines for frame-rate control, and `0x42` `COM17` DSP color bar) follows the OmniVision
//! OV7725 datasheet and Linux mainline `drivers/media/i2c/ov772x.c`.
//!
//! Status: `untested on board` (verified with a stateful 8-bit SCCB I2C mock and RV32IMC LTO
//! audit).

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

/// Default 7-bit I2C / SCCB slave address of the OV7725 (`0x21`; 8-bit write `0x42`).
pub const DEFAULT_ADDR: u8 = 0x21;

/// Expected product ID byte (`PID` `0x0A` = `0x77`).
pub const CHIP_ID_HIGH: u8 = 0x77;

/// Expected version byte (`VER` `0x0B` = `0x21`).
pub const CHIP_ID_LOW: u8 = 0x21;

/// Combined 16-bit expected chip identifier (`0x7721`).
pub const CHIP_ID: u16 = 0x7721;

/// Native VGA width in pixels (`640`).
pub const FULL_WIDTH: u16 = 640;

/// Native VGA height in lines (`480`).
pub const FULL_HEIGHT: u16 = 480;

/// Minimum manual exposure in whole sensor lines.
pub const MIN_EXPOSURE_LINES: u16 = 1;

/// Hardware exposure margin below vertical total lines (`max_exposure = vts - EXPOSURE_MARGIN`).
pub const EXPOSURE_MARGIN: u16 = 2;

/// Minimum Q8.8 fixed-point gain (`1.0x` = `256`).
pub const MIN_GAIN_Q8: u16 = 256;

/// Maximum Q8.8 fixed-point gain (`31.0x` = `7936`, register code `0xFF`).
pub const MAX_GAIN_Q8: u16 = 7_936;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Maximum 16-bit dummy lines (`DM_LNH:DM_LNL`).
const MAX_DUMMY_LINES: u16 = 0x7FFF;

/// OV7725 8-bit SCCB register addresses.
pub mod reg {
    /// Gain control (`[7:4]` binary doublers, `[3:0]` 1/16 fractional steps).
    pub const GAIN: u8 = 0x00;
    /// Manual exposure high byte (`AECH`, bits `[15:8]`).
    pub const AECH: u8 = 0x08;
    /// Common control 2 (`bit 4` = soft sleep, `[1:0]` = output drive strength).
    pub const COM2: u8 = 0x09;
    /// Product ID MSB (`0x77`).
    pub const PID: u8 = 0x0A;
    /// Product ID LSB (`0x21`).
    pub const VER: u8 = 0x0B;
    /// Common control 3 (`bit 7` = VFLIP, `bit 6` = HFLIP, `bit 3` = YUV swap).
    pub const COM3: u8 = 0x0C;
    /// Common control 4 (PLL control).
    pub const COM4: u8 = 0x0D;
    /// Manual exposure low byte (`AEC`, bits `[7:0]`).
    pub const AEC: u8 = 0x10;
    /// Internal clock prescaler.
    pub const CLKRC: u8 = 0x11;
    /// Common control 7 (reset, QVGA/VGA resolution, RGB565/YUV format).
    pub const COM7: u8 = 0x12;
    /// Common control 8 (AEC / AGC / AWB enable flags).
    pub const COM8: u8 = 0x13;
    /// Horizontal sensor start.
    pub const HSTART: u8 = 0x17;
    /// Horizontal sensor size.
    pub const HSIZE: u8 = 0x18;
    /// Vertical sensor start.
    pub const VSTRT: u8 = 0x19;
    /// Vertical sensor size.
    pub const VSIZE: u8 = 0x1A;
    /// Horizontal output size (`HOUTSIZE = width >> 2`).
    pub const HOUTSIZE: u8 = 0x29;
    /// Vertical output size (`VOUTSIZE = height >> 1`).
    pub const VOUTSIZE: u8 = 0x2C;
    /// Dummy line insertion low byte (`DM_LNL`).
    pub const DM_LNL: u8 = 0x33;
    /// Dummy line insertion high byte (`DM_LNH`).
    pub const DM_LNH: u8 = 0x34;
    /// Common control 17 (`bit 3` = DSP color bar test pattern).
    pub const COM17: u8 = 0x42;
}

/// OV7725 register bit masks and constants.
pub mod bits {
    /// `COM2`: Active streaming with 2x I/O drive capability.
    pub const COM2_ACTIVE: u8 = 0x01;
    /// `COM2`: Software sleep / standby.
    pub const COM2_SOFT_SLEEP: u8 = 0x11;

    /// `COM3`: Vertical flip enable.
    pub const COM3_VFLIP: u8 = 0x80;
    /// `COM3`: Horizontal mirror enable.
    pub const COM3_HFLIP: u8 = 0x40;
    /// `COM3`: Swap Y/UV byte order (`UYVY` when set, `YUYV` when cleared).
    pub const COM3_SWAP_YUV: u8 = 0x08;

    /// `COM7`: SCCB software reset.
    pub const COM7_RESET: u8 = 0x80;
    /// `COM7`: Select QVGA (`320x240`) timing instead of VGA (`640x480`).
    pub const COM7_RES_QVGA: u8 = 0x40;
    /// `COM7`: `RGB565` format bits (`OFMT_RGB | FMT_RGB565`).
    pub const COM7_FMT_RGB565: u8 = 0x06;
    /// `COM7`: `YUV` format bits (`OFMT_YUV`).
    pub const COM7_FMT_YUV: u8 = 0x00;

    /// `COM8`: Fast AEC + unlimited step size base bits.
    pub const COM8_BASE: u8 = 0xC0;
    /// `COM8`: Auto gain control enable (`AGC`).
    pub const COM8_AGC: u8 = 0x04;
    /// `COM8`: Auto white balance enable (`AWB`).
    pub const COM8_AWB: u8 = 0x02;
    /// `COM8`: Auto exposure control enable (`AEC`).
    pub const COM8_AEC: u8 = 0x01;

    /// `COM17`: DSP color bar test pattern enable.
    pub const COM17_COLORBAR: u8 = 0x08;
}

/// Output pixel format supported by the OV7725 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 16-bit `RGB565`.
    Rgb565,
    /// 16-bit YUV 4:2:2 `YUYV`.
    Yuyv,
    /// 16-bit YUV 4:2:2 `UYVY`.
    Uyvy,
}

impl PixelFormat {
    /// Returns the `COM7` format bits for `self`.
    pub const fn com7_bits(self) -> u8 {
        match self {
            Self::Rgb565 => bits::COM7_FMT_RGB565,
            Self::Yuyv | Self::Uyvy => bits::COM7_FMT_YUV,
        }
    }

    /// Returns `true` when `COM3.SWAP_YUV` must be set (`UYVY`).
    pub const fn swap_yuv(self) -> bool {
        matches!(self, Self::Uyvy)
    }
}

/// Resolution presets supported by the OV7725 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `320 x 240` QVGA @ 60.0 FPS.
    Qvga320x240,
    /// `640 x 480` VGA @ 60.0 FPS.
    Vga640x480,
}

/// Static window and timing parameters for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Output width in pixels.
    pub width: u16,
    /// Output height in lines.
    pub height: u16,
    /// Horizontal sensor start (`HSTART`).
    pub hstart: u8,
    /// Horizontal sensor size (`HSIZE`).
    pub hsize: u8,
    /// Vertical sensor start (`VSTRT`).
    pub vstrt: u8,
    /// Vertical sensor size (`VSIZE`).
    pub vsize: u8,
    /// Base vertical total lines (`VTS` with `dummy_lines == 0`).
    pub base_vts: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`600` = `60.0 fps`).
    pub nominal_fps_x10: u32,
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
        let max_lines = if vts > EXPOSURE_MARGIN {
            vts - EXPOSURE_MARGIN
        } else {
            MIN_EXPOSURE_LINES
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

    /// Returns `(min_vts, max_vts)` valid for this mode based on `0..=MAX_DUMMY_LINES`.
    pub const fn vts_limits(self) -> (u16, u16) {
        (self.base_vts, self.base_vts.saturating_add(MAX_DUMMY_LINES))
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
    /// frame period minus `vblank_guard_us` and the `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `MIN_EXPOSURE_LINES..=max(vts - 2, 1)` and never
    /// stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_max = if hw_sub < MIN_EXPOSURE_LINES {
            MIN_EXPOSURE_LINES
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

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us` and
    /// the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

const _: () = {
    let qvga = Mode::Qvga320x240.info();
    assert!(qvga.frame_period_us(qvga.base_vts) == 16_652);
    assert!(qvga.budget_capped_exposure_lines(qvga.base_vts, u32::MAX, 0) == 276);
    assert!(qvga.max_exposure_us(qvga.base_vts, 0) == 16_532);
    assert!(qvga.max_exposure_us(qvga.base_vts, 1_000) <= 15_652);
    assert!(
        qvga.budget_capped_exposure_lines(qvga.base_vts, 10_000, u32::MAX) == MIN_EXPOSURE_LINES
    );

    let vga = Mode::Vga640x480.info();
    assert!(vga.frame_period_us(vga.base_vts) == 16_677);
    assert!(vga.budget_capped_exposure_lines(vga.base_vts, u32::MAX, 0) == 508);
    assert!(vga.max_exposure_us(vga.base_vts, 0) == 16_612);
    assert!(vga.max_exposure_us(vga.base_vts, 1_000) <= 15_677);
    assert!(vga.budget_capped_exposure_lines(vga.base_vts, 10_000, u32::MAX) == MIN_EXPOSURE_LINES);
};

impl Mode {
    /// Returns static window and timing descriptors for `self`.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hstart: 0x3F,
                hsize: 0x50,
                vstrt: 0x03,
                vsize: 0x78,
                base_vts: 278,
                line_time_100ns: 599, // 278 * 59.9 us = 16.65 ms (~60.0 fps)
                nominal_fps_x10: 600,
            },
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hstart: 0x23,
                hsize: 0xA0,
                vstrt: 0x07,
                vsize: 0xF0,
                base_vts: 510,
                line_time_100ns: 327, // 510 * 32.7 us = 16.68 ms (~60.0 fps)
                nominal_fps_x10: 600,
            },
        }
    }
}

/// Encodes a Q8.8 fixed-point gain (`256` = `1.0x`) into the OV7725 8-bit `GAIN` (`0x00`) code.
pub const fn gain_q8_to_code(gain_q8: u16) -> u8 {
    let clamped = if gain_q8 < MIN_GAIN_Q8 {
        MIN_GAIN_Q8
    } else if gain_q8 > MAX_GAIN_Q8 {
        MAX_GAIN_Q8
    } else {
        gain_q8
    };
    if clamped < 512 {
        ((clamped >> 4) - 16) as u8
    } else if clamped < 1_024 {
        0x10 | (((clamped >> 5) - 16) as u8)
    } else if clamped < 2_048 {
        0x30 | (((clamped >> 6) - 16) as u8)
    } else if clamped < 4_096 {
        0x70 | (((clamped >> 7) - 16) as u8)
    } else {
        let frac = (clamped >> 8).saturating_sub(16);
        0xF0 | (if frac > 15 { 15 } else { frac as u8 })
    }
}

/// Decodes an OV7725 8-bit `GAIN` (`0x00`) register value back into Q8.8 fixed-point gain.
pub const fn code_to_gain_q8(code: u8) -> u16 {
    let shift = (code >> 4).count_ones();
    let base = (16 + (code & 0x0F) as u16) << 4;
    base.saturating_mul(1u16 << shift)
}

/// Initialization parameters for [`Ov7725::init`] / [`Ov7725::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Resolution preset (`Qvga320x240` or `Vga640x480`).
    pub mode: Mode,
    /// Output pixel format (`Rgb565`, `Yuyv`, or `Uyvy`).
    pub format: PixelFormat,
    /// Enable automatic exposure and gain control (`false` = manual exposure/gain).
    pub auto_exposure_gain: bool,
    /// Enable horizontal mirror.
    pub hflip: bool,
    /// Enable vertical flip.
    pub vflip: bool,
    /// Enable DSP color bar test pattern (`COM17.bit3`).
    pub colorbar: bool,
}

impl SensorConfig {
    /// Default configuration: `VGA 640x480`, `RGB565`, manual AEC/AGC, normal orientation.
    pub const fn new() -> Self {
        Self {
            mode: Mode::Vga640x480,
            format: PixelFormat::Rgb565,
            auto_exposure_gain: false,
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

/// OmniVision OV7725 VGA 60 FPS DVP CMOS camera sensor driver.
#[derive(Debug)]
pub struct Ov7725<I> {
    i2c: I,
    addr: u8,
    configured: bool,
    mode: Mode,
    format: PixelFormat,
    vts: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
}

impl<I> Ov7725<I> {
    /// Wraps an I2C bus using the default OV7725 SCCB address (`0x21`) without bus I/O.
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
            mode: default_mode,
            format: PixelFormat::Rgb565,
            vts: default_mode.info().base_vts,
            hflip: false,
            vflip: false,
            streaming: false,
        }
    }

    /// Returns the active 7-bit I2C / SCCB address.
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

    /// Returns `true` when streaming is enabled.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active vertical total line count (`base_vts + dummy_lines`).
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.info().frame_period_us(self.vts)
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.info().max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Releases the underlying I2C bus handle.
    pub fn free(self) -> I {
        self.i2c
    }

    const fn com3_value(&self) -> u8 {
        let mut val = 0u8;
        if self.vflip {
            val |= bits::COM3_VFLIP;
        }
        if self.hflip {
            val |= bits::COM3_HFLIP;
        }
        if self.format.swap_yuv() {
            val |= bits::COM3_SWAP_YUV;
        }
        val
    }

    const fn com7_value(&self) -> u8 {
        let res = match self.mode {
            Mode::Qvga320x240 => bits::COM7_RES_QVGA,
            Mode::Vga640x480 => 0,
        };
        res | self.format.com7_bits()
    }

    fn compute_dummy_lines_for_fps(&self, fps_x10: u32) -> Result<(u16, u16, u32)> {
        if fps_x10 == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let info = self.mode.info();
        let target_period_100ns = 100_000_000u32 / fps_x10;
        let raw_vts = target_period_100ns / info.line_time_100ns;
        let max_vts = info.base_vts.saturating_add(MAX_DUMMY_LINES);
        let vts = if raw_vts < info.base_vts as u32 {
            info.base_vts
        } else if raw_vts > max_vts as u32 {
            max_vts
        } else {
            raw_vts as u16
        };
        let dummy = vts.saturating_sub(info.base_vts);
        let achieved_period = (vts as u32).saturating_mul(info.line_time_100ns);
        let achieved_fps_x10 = 100_000_000u32.checked_div(achieved_period).unwrap_or(0);
        Ok((vts, dummy, achieved_fps_x10))
    }
}

impl<I> SensorTimingInfo for Ov7725<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let info = self.mode.info();
        // Exact integer PLL ratios at 24 MHz XCLK (COM4 = 4x PLL, CLKRC = /2 prescaler):
        // VGA:  24 MHz * 4 / (2 * 2) = 24 MHz, HTS = 784 -> 32.7 us/line (~60.0 fps).
        // QVGA: 24 MHz * 4 / (2 * 4) = 12 MHz, HTS = 719 -> 59.9 us/line (~60.0 fps).
        let (pll_sysdiv, hts) = match self.mode {
            Mode::Vga640x480 => (2, 784),
            Mode::Qvga320x240 => (4, 719),
        };
        SensorClockProfile {
            xclk_hz: 24_000_000,
            pll_mult: 4,
            pll_prediv: 2,
            pll_sysdiv,
            hts,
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

impl<I: I2c> Ov7725<I> {
    /// Reads the 16-bit OV7725 chip identifier from `PID` (`0x0A`) and `VER` (`0x0B`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::PID)?;
        let lo = self.read_reg(reg::VER)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes the sensor and verifies `0x0A == 0x77` and `0x0B == 0x21`.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues an SCCB software reset (`COM7 = 0x80`), waits for recovery, and enters soft sleep.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::COM7, bits::COM7_RESET)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::COM2, bits::COM2_SOFT_SLEEP)
    }

    /// Probes, soft-resets, configures mode, pixel format, AEC/AGC mode, flips, and colorbar.
    pub fn init<D: DelayNs>(&mut self, config: &SensorConfig, delay: &mut D) -> Result<u16> {
        let id = self.probe()?;
        self.soft_reset(delay)?;

        self.hflip = config.hflip;
        self.vflip = config.vflip;

        // 4x PLL with /2 prescaler for 60 FPS nominal timing.
        self.write_reg(reg::COM4, 0x41)?;
        self.write_reg(reg::CLKRC, 0x01)?;

        self.configure_mode(config.mode, config.format)?;
        self.set_auto_exposure_gain(config.auto_exposure_gain)?;
        self.set_colorbar(config.colorbar)?;
        self.stream_off()?;
        Ok(id)
    }

    /// Programs window geometry, `COM7`, `COM3`, and output size registers for `(mode, format)`.
    pub fn configure_mode(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.format = format;
        self.vts = info.base_vts;

        self.write_reg(reg::COM7, self.com7_value())?;
        self.write_reg(reg::COM3, self.com3_value())?;
        self.write_reg(reg::HSTART, info.hstart)?;
        self.write_reg(reg::HSIZE, info.hsize)?;
        self.write_reg(reg::VSTRT, info.vstrt)?;
        self.write_reg(reg::VSIZE, info.vsize)?;
        self.write_reg(reg::HOUTSIZE, (info.width >> 2) as u8)?;
        self.write_reg(reg::VOUTSIZE, (info.height >> 1) as u8)?;
        self.write_reg(reg::DM_LNL, 0x00)?;
        self.write_reg(reg::DM_LNH, 0x00)?;
        self.configured = true;
        Ok(())
    }

    /// Enables (`true`) or disables (`false`, manual mode) internal AEC and AGC in `COM8`.
    pub fn set_auto_exposure_gain(&mut self, enable: bool) -> Result<()> {
        let val = if enable {
            bits::COM8_BASE | bits::COM8_AGC | bits::COM8_AWB | bits::COM8_AEC
        } else {
            bits::COM8_BASE
        };
        self.write_reg(reg::COM8, val)
    }

    /// Enables or disables the DSP color bar test pattern (`COM17.bit3`).
    pub fn set_colorbar(&mut self, enable: bool) -> Result<()> {
        self.write_reg(reg::COM17, if enable { bits::COM17_COLORBAR } else { 0x00 })
    }

    /// Sets manual exposure directly in whole sensor lines, clamped to `[1, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .max(MIN_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        let [hi, lo] = clamped.to_be_bytes();
        self.write_reg(reg::AECH, hi)?;
        self.write_reg(reg::AEC, lo)?;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin. Returns written lines.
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

    /// Reads the live 16-bit manual exposure line count (`AECH:AEC`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::AECH)?;
        let lo = self.read_reg(reg::AEC)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the live manual exposure converted to microseconds.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines()?))
    }

    /// Reads the live `GAIN` (`0x00`) register converted to Q8.8 fixed-point multiplier.
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        Ok(code_to_gain_q8(self.read_reg(reg::GAIN)?))
    }

    /// Reads the live `(hflip, vflip)` flags from `COM3` (`0x0C`).
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        let val = self.read_reg(reg::COM3)?;
        Ok(((val & bits::COM3_HFLIP) != 0, (val & bits::COM3_VFLIP) != 0))
    }

    /// Reads one 8-bit register over SCCB / I2C.
    pub fn read_reg(&mut self, addr: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &[addr], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit register over SCCB / I2C.
    pub fn write_reg(&mut self, addr: u8, value: u8) -> Result<()> {
        self.i2c
            .write(self.addr, &[addr, value])
            .map_err(i2c_status)
    }
}

impl<I: I2c> CameraControl for Ov7725<I> {
    fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::COM2, bits::COM2_ACTIVE)?;
        self.streaming = true;
        Ok(())
    }

    fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::COM2, bits::COM2_SOFT_SLEEP)?;
        self.streaming = false;
        Ok(())
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let [hi, lo] = lines.to_be_bytes();
        self.write_reg(reg::AECH, hi)?;
        self.write_reg(reg::AEC, lo)?;
        Ok(lines as u32)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        self.write_reg(reg::GAIN, code)?;
        Ok(code as u16)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, dummy, achieved) = self.compute_dummy_lines_for_fps(fps_x10)?;
        let [hi, lo] = dummy.to_be_bytes();
        self.write_reg(reg::DM_LNL, lo)?;
        self.write_reg(reg::DM_LNH, hi)?;
        self.vts = vts;
        Ok(achieved)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::COM3, self.com3_value())
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::COM3, self.com3_value())
    }
}

impl<I: I2c> BudgetCappedExposure for Ov7725<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov7725::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov7725::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov7725::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov7725<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov7725::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let info = self.mode.info();
        let (min_vts, max_vts) = info.vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        let dummy = applied.saturating_sub(info.base_vts);
        let [hi, lo] = dummy.to_be_bytes();
        self.write_reg(reg::DM_LNL, lo)?;
        self.write_reg(reg::DM_LNH, hi)?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov7725<I> {
    /// Async twin of [`Ov7725::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::PID).await?;
        let lo = self.read_reg_async(reg::VER).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Ov7725::probe`].
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Ov7725::soft_reset`].
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::COM7, bits::COM7_RESET).await?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::COM2, bits::COM2_SOFT_SLEEP).await
    }

    /// Async twin of [`Ov7725::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &SensorConfig,
        delay: &mut D,
    ) -> Result<u16> {
        let id = self.probe_async().await?;
        self.soft_reset_async(delay).await?;

        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.write_reg_async(reg::COM4, 0x41).await?;
        self.write_reg_async(reg::CLKRC, 0x01).await?;

        self.configure_mode_async(config.mode, config.format)
            .await?;
        self.set_auto_exposure_gain_async(config.auto_exposure_gain)
            .await?;
        self.set_colorbar_async(config.colorbar).await?;
        self.stream_off_async().await?;
        Ok(id)
    }

    /// Async twin of [`Ov7725::configure_mode`].
    pub async fn configure_mode_async(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.format = format;
        self.vts = info.base_vts;

        self.write_reg_async(reg::COM7, self.com7_value()).await?;
        self.write_reg_async(reg::COM3, self.com3_value()).await?;
        self.write_reg_async(reg::HSTART, info.hstart).await?;
        self.write_reg_async(reg::HSIZE, info.hsize).await?;
        self.write_reg_async(reg::VSTRT, info.vstrt).await?;
        self.write_reg_async(reg::VSIZE, info.vsize).await?;
        self.write_reg_async(reg::HOUTSIZE, (info.width >> 2) as u8)
            .await?;
        self.write_reg_async(reg::VOUTSIZE, (info.height >> 1) as u8)
            .await?;
        self.write_reg_async(reg::DM_LNL, 0x00).await?;
        self.write_reg_async(reg::DM_LNH, 0x00).await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`Ov7725::set_auto_exposure_gain`].
    pub async fn set_auto_exposure_gain_async(&mut self, enable: bool) -> Result<()> {
        let val = if enable {
            bits::COM8_BASE | bits::COM8_AGC | bits::COM8_AWB | bits::COM8_AEC
        } else {
            bits::COM8_BASE
        };
        self.write_reg_async(reg::COM8, val).await
    }

    /// Async twin of [`Ov7725::set_colorbar`].
    pub async fn set_colorbar_async(&mut self, enable: bool) -> Result<()> {
        self.write_reg_async(reg::COM17, if enable { bits::COM17_COLORBAR } else { 0x00 })
            .await
    }

    /// Async twin of [`Ov7725::set_exposure_lines`].
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .max(MIN_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        let [hi, lo] = clamped.to_be_bytes();
        self.write_reg_async(reg::AECH, hi).await?;
        self.write_reg_async(reg::AEC, lo).await?;
        Ok(clamped)
    }

    /// Async twin of [`Ov7725::set_budget_capped_exposure_us`].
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

    /// Async twin of [`Ov7725::read_exposure_lines`].
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::AECH).await?;
        let lo = self.read_reg_async(reg::AEC).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Ov7725::read_exposure_us`].
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines_async().await?))
    }

    /// Async twin of [`Ov7725::read_gain_q8`].
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        Ok(code_to_gain_q8(self.read_reg_async(reg::GAIN).await?))
    }

    /// Async twin of [`Ov7725::read_flips`].
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        let val = self.read_reg_async(reg::COM3).await?;
        Ok(((val & bits::COM3_HFLIP) != 0, (val & bits::COM3_VFLIP) != 0))
    }

    /// Async twin of [`Ov7725::read_reg`].
    pub async fn read_reg_async(&mut self, addr: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &[addr], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`Ov7725::write_reg`].
    pub async fn write_reg_async(&mut self, addr: u8, value: u8) -> Result<()> {
        self.i2c
            .write(self.addr, &[addr, value])
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov7725<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::COM2, bits::COM2_ACTIVE).await?;
        self.streaming = true;
        Ok(())
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::COM2, bits::COM2_SOFT_SLEEP)
            .await?;
        self.streaming = false;
        Ok(())
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let [hi, lo] = lines.to_be_bytes();
        self.write_reg_async(reg::AECH, hi).await?;
        self.write_reg_async(reg::AEC, lo).await?;
        Ok(lines as u32)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        self.write_reg_async(reg::GAIN, code).await?;
        Ok(code as u16)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, dummy, achieved) = self.compute_dummy_lines_for_fps(fps_x10)?;
        let [hi, lo] = dummy.to_be_bytes();
        self.write_reg_async(reg::DM_LNL, lo).await?;
        self.write_reg_async(reg::DM_LNH, hi).await?;
        self.vts = vts;
        Ok(achieved)
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::COM3, self.com3_value()).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::COM3, self.com3_value()).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov7725<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov7725::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov7725::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov7725::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov7725<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov7725::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let info = self.mode.info();
        let (min_vts, max_vts) = info.vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        let dummy = applied.saturating_sub(info.base_vts);
        let [hi, lo] = dummy.to_be_bytes();
        self.write_reg_async(reg::DM_LNL, lo).await?;
        self.write_reg_async(reg::DM_LNH, hi).await?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_both_modes() {
        for mode in [Mode::Qvga320x240, Mode::Vga640x480] {
            let info = mode.info();
            let vts = info.base_vts;
            let period_us = info.frame_period_us(vts);
            assert!((16_500..=16_800).contains(&period_us));

            let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
            assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
            assert_eq!(
                info.max_exposure_us(vts, 0),
                info.lines_to_exposure_us(lines_0)
            );

            let guard_us = 1_500;
            let lines_guarded = info.budget_capped_exposure_lines(vts, 50_000, guard_us);
            let actual_us = info.lines_to_exposure_us(lines_guarded);
            assert!(actual_us <= period_us - guard_us);
            assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

            let small_lines = info.budget_capped_exposure_lines(vts, 4_000, guard_us);
            assert_eq!(small_lines, info.exposure_us_to_lines(4_000, vts));

            // Guard larger than frame period clamps cleanly to MIN_EXPOSURE_LINES.
            assert_eq!(
                info.budget_capped_exposure_lines(vts, 10_000, period_us + 500),
                MIN_EXPOSURE_LINES
            );
            // Degenerate tiny VTS stays safe.
            assert_eq!(
                info.budget_capped_exposure_lines(1, 10_000, 0),
                MIN_EXPOSURE_LINES
            );
        }
    }
}
