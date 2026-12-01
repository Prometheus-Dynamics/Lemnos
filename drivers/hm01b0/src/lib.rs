//! `#![no_std]` driver for the Himax HM01B0 ultra-low-power monochrome CMOS image sensor.
//!
//! Register map (`0x0000`/`0x0001` chip ID `0x01B0`, `0x0100` mode select including standby,
//! continuous streaming, and programmable N-frame one-shot capture, `0x0101` orientation,
//! `0x0103` software reset, `0x0104` group parameter hold, `0x0202..=0x020F` exposure & gain,
//! `0x0340..=0x0390` timing/binning, and `0x0601` test pattern) follows the Himax HM01B0-MWA
//! datasheet.
//!
//! Status: `untested on board` (verified with a stateful 16-bit I2C mock and RV32IMC LTO audit).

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

/// Default 7-bit I2C slave address of the HM01B0 (`0x24`; 8-bit write `0x48`).
pub const DEFAULT_ADDR: u8 = 0x24;

/// Expected model ID high byte (`0x0000` = `0x01`).
pub const CHIP_ID_HIGH: u8 = 0x01;

/// Expected model ID low byte (`0x0001` = `0xB0`).
pub const CHIP_ID_LOW: u8 = 0xB0;

/// Combined 16-bit expected chip identifier (`0x01B0`).
pub const CHIP_ID: u16 = 0x01B0;

/// Full QVGA monochrome array width in pixels (`324`).
pub const FULL_WIDTH: u16 = 324;

/// Full QVGA monochrome array height in lines (`244`).
pub const FULL_HEIGHT: u16 = 244;

/// Minimum manual exposure in whole sensor lines (`2` per HM01B0 datasheet).
pub const MIN_EXPOSURE_LINES: u16 = 2;

/// Hardware exposure margin below vertical total lines (`max_exposure = vts - EXPOSURE_MARGIN`).
pub const EXPOSURE_MARGIN: u16 = 2;

/// Minimum Q8.8 fixed-point gain (`1.0x` = `256`).
pub const MIN_GAIN_Q8: u16 = 256;

/// Maximum Q8.8 fixed-point gain (`8x` analog * `~3.996x` digital = `8184`).
pub const MAX_GAIN_Q8: u16 = 8_184;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Maximum 16-bit frame length lines (`VTS`).
const MAX_VTS: u16 = 0x7FFF;

/// HM01B0 16-bit big-endian I2C register addresses.
pub mod reg {
    /// Model ID high byte (`0x01`).
    pub const MODEL_ID_H: u16 = 0x0000;
    /// Model ID low byte (`0xB0`).
    pub const MODEL_ID_L: u16 = 0x0001;
    /// Silicon revision byte.
    pub const SILICON_REV: u16 = 0x0002;

    /// Operating mode select (`0x00` standby, `0x01` stream, `0x03` N-frame, `0x05` HW trigger).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Image orientation (`bit 0` = HFLIP, `bit 1` = VFLIP).
    pub const IMAGE_ORIENTATION: u16 = 0x0101;
    /// Software reset (write `0x00` to reset).
    pub const SW_RESET: u16 = 0x0103;
    /// Group parameter hold (`0x01` commits staged timing/exposure/gain updates).
    pub const GRP_PARAM_HOLD: u16 = 0x0104;
    /// Programmable frame count for N-frame streaming mode (`1..=255`).
    pub const PMU_PROGRAMMABLE_FRAMECNT: u16 = 0x0105;

    /// Manual exposure integration time high byte (lines).
    pub const INTEGRATION_H: u16 = 0x0202;
    /// Manual exposure integration time low byte (lines).
    pub const INTEGRATION_L: u16 = 0x0203;
    /// Analog gain (`[6:4]` power-of-two shift: `0x00`=1x, `0x10`=2x, `0x20`=4x, `0x30`=8x).
    pub const ANALOG_GAIN: u16 = 0x0205;
    /// Digital gain high byte (`[1:0]`).
    pub const DIGITAL_GAIN_H: u16 = 0x020E;
    /// Digital gain low byte (`[7:0]`, Q2.6 / Q8.8 fixed-point where `0x0100` = `1.0x`).
    pub const DIGITAL_GAIN_L: u16 = 0x020F;

    /// Frame length lines (`VTS`) high byte.
    pub const FRAME_LENGTH_LINES_H: u16 = 0x0340;
    /// Frame length lines (`VTS`) low byte.
    pub const FRAME_LENGTH_LINES_L: u16 = 0x0341;
    /// Line length pixel clocks (`HTS`) high byte.
    pub const LINE_LENGTH_PCK_H: u16 = 0x0342;
    /// Line length pixel clocks (`HTS`) low byte.
    pub const LINE_LENGTH_PCK_L: u16 = 0x0343;
    /// Horizontal readout step (`0x01` full, `0x03` 2x2 binned).
    pub const READOUT_X: u16 = 0x0383;
    /// Vertical readout step (`0x01` full, `0x03` 2x2 binned).
    pub const READOUT_Y: u16 = 0x0387;
    /// Binning mode (`0x00` full, `0x03` 2x2 binned).
    pub const BINNING_MODE: u16 = 0x0390;

    /// Test pattern selector (`0x00` off, `0x01` bar pattern, `0x11` walking-1).
    pub const TEST_PATTERN_MODE: u16 = 0x0601;

    /// Auto-exposure control (`0x00` manual, `0x01` AE enabled).
    pub const AE_CTRL: u16 = 0x2100;

    /// QVGA window enable (`0x01` = 324x244 active window).
    pub const QVGA_WIN_EN: u16 = 0x3010;
    /// Output interface bit-width control (`0x02` 8-bit DVP, `0x42` 4-bit, `0x22` 1-bit serial).
    pub const BIT_CONTROL: u16 = 0x3059;
}

/// HM01B0 register bit masks and command values.
pub mod bits {
    /// `MODE_SELECT`: Standby mode.
    pub const MODE_STANDBY: u8 = 0x00;
    /// `MODE_SELECT`: Continuous frame streaming.
    pub const MODE_STREAMING: u8 = 0x01;
    /// `MODE_SELECT`: Stream `PMU_PROGRAMMABLE_FRAMECNT` frames then return to standby.
    pub const MODE_STREAMING_N_FRAMES: u8 = 0x03;
    /// `MODE_SELECT`: Hardware-triggered capture.
    pub const MODE_STREAMING_HW_TRIG: u8 = 0x05;

    /// `IMAGE_ORIENTATION`: Horizontal mirror bit.
    pub const ORIENT_HFLIP: u8 = 0x01;
    /// `IMAGE_ORIENTATION`: Vertical flip bit.
    pub const ORIENT_VFLIP: u8 = 0x02;

    /// `GRP_PARAM_HOLD`: Commit staged parameter updates.
    pub const GRP_HOLD_COMMIT: u8 = 0x01;
}

/// Output data bus width for the HM01B0 (`BIT_CONTROL`, `0x3059`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DataBusWidth {
    /// 8-bit parallel monochrome DVP (`0x02`).
    Bits8,
    /// 4-bit nibble DVP (`0x42`).
    Bits4,
    /// 1-bit serial output (`0x22`).
    Bits1,
}

impl DataBusWidth {
    /// Returns the `BIT_CONTROL` register byte.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Bits8 => 0x02,
            Self::Bits4 => 0x42,
            Self::Bits1 => 0x22,
        }
    }
}

/// Diagnostic test pattern modes (`TEST_PATTERN_MODE`, `0x0601`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TestPattern {
    /// Normal sensor image output (`0x00`).
    Off,
    /// Monochrome vertical bar test pattern (`0x01`).
    ColorBar,
    /// Walking-1 bit test pattern (`0x11`).
    Walking1,
}

impl TestPattern {
    /// Returns the `TEST_PATTERN_MODE` register byte.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Off => 0x00,
            Self::ColorBar => 0x01,
            Self::Walking1 => 0x11,
        }
    }
}

/// Resolution presets supported by the HM01B0 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `160 x 120` QQVGA (2x2 binned ultra-low-power mode, nominal 30 fps).
    Qqvga160x120,
    /// `324 x 244` QVGA (full monochrome array, nominal 30 fps).
    Qvga324x244,
}

/// Static geometry and timing descriptors for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Output width in pixels.
    pub width: u16,
    /// Output height in lines.
    pub height: u16,
    /// Default line length in pixel clocks (`HTS`).
    pub hts: u16,
    /// Default frame length in lines (`VTS`).
    pub vts_default: u16,
    /// Minimum safe `VTS` in lines.
    pub min_vts: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`300` = `30.0 fps`).
    pub nominal_fps_x10: u32,
    /// `READOUT_X` / `READOUT_Y` register byte (`0x01` full, `0x03` 2x2 binned).
    pub readout_step: u8,
    /// `BINNING_MODE` register byte (`0x00` full, `0x03` 2x2 binned).
    pub binning_mode: u8,
}

impl ModeInfo {
    /// Converts `exposure_us` to whole sensor lines clamped to `[2, vts - EXPOSURE_MARGIN]`.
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

    /// Returns `(min_vts, max_vts)` valid for this mode.
    pub const fn vts_limits(self) -> (u16, u16) {
        (self.min_vts, MAX_VTS)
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
    /// Guarantees the returned line count is in `MIN_EXPOSURE_LINES..=max(vts - 2, 2)` and never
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
    let qqvga = Mode::Qqvga160x120.info();
    assert!(qqvga.frame_period_us(qqvga.vts_default) == 33_317);
    assert!(qqvga.budget_capped_exposure_lines(qqvga.vts_default, u32::MAX, 0) == 262);
    assert!(qqvga.max_exposure_us(qqvga.vts_default, 0) == 33_064);
    assert!(qqvga.max_exposure_us(qqvga.vts_default, 2_000) <= 31_317);
    assert!(
        qqvga.budget_capped_exposure_lines(qqvga.vts_default, 10_000, u32::MAX)
            == MIN_EXPOSURE_LINES
    );

    let qvga = Mode::Qvga324x244.info();
    assert!(qvga.frame_period_us(qvga.vts_default) == 33_331);
    assert!(qvga.budget_capped_exposure_lines(qvga.vts_default, u32::MAX, 0) == 370);
    assert!(qvga.max_exposure_us(qvga.vts_default, 0) == 33_152);
    assert!(qvga.max_exposure_us(qvga.vts_default, 2_000) <= 31_331);
    assert!(
        qvga.budget_capped_exposure_lines(qvga.vts_default, 10_000, u32::MAX) == MIN_EXPOSURE_LINES
    );
};

impl Mode {
    /// Returns static window and timing descriptors for `self`.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qqvga160x120 => ModeInfo {
                width: 160,
                height: 120,
                hts: 0x00D8,         // 216
                vts_default: 0x0108, // 264
                min_vts: 140,
                line_time_100ns: 1_262, // 264 * 126.2 us = 33.32 ms (~30.0 fps)
                nominal_fps_x10: 300,
                readout_step: 0x03,
                binning_mode: 0x03,
            },
            Self::Qvga324x244 => ModeInfo {
                width: 324,
                height: 244,
                hts: 0x0178,         // 376
                vts_default: 0x0174, // 372
                min_vts: 264,
                line_time_100ns: 896, // 372 * 89.6 us = 33.33 ms (~30.0 fps)
                nominal_fps_x10: 300,
                readout_step: 0x01,
                binning_mode: 0x00,
            },
        }
    }
}

/// Splits a Q8.8 fixed-point gain (`256` = `1.0x`) into `(ANALOG_GAIN, DIGITAL_GAIN)`.
///
/// `ANALOG_GAIN` encodes power-of-two analog gain (`0x00`=1x, `0x10`=2x, `0x20`=4x, `0x30`=8x)
/// and `DIGITAL_GAIN` encodes fine Q8.8 gain (`0x0100..=0x03FF`).
pub const fn split_gain_q8(gain_q8: u16) -> (u8, u16) {
    let clamped = if gain_q8 < MIN_GAIN_Q8 {
        MIN_GAIN_Q8
    } else if gain_q8 > MAX_GAIN_Q8 {
        MAX_GAIN_Q8
    } else {
        gain_q8
    };
    if clamped < 512 {
        (0x00, clamped)
    } else if clamped < 1_024 {
        (0x10, clamped >> 1)
    } else if clamped < 2_048 {
        (0x20, clamped >> 2)
    } else {
        let dig = clamped >> 3;
        (0x30, if dig > 0x03FF { 0x03FF } else { dig })
    }
}

/// Reconstructs Q8.8 gain from `(ANALOG_GAIN, DIGITAL_GAIN)` registers.
pub const fn combine_gain_q8(analog_reg: u8, digital_reg: u16) -> u16 {
    let shift = ((analog_reg >> 4) & 0x07) as u32;
    let clamped_shift = if shift > 3 { 3 } else { shift };
    (digital_reg & 0x03FF).saturating_mul(1u16 << clamped_shift)
}

/// Initialization parameters for [`Hm01b0::init`] / [`Hm01b0::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Resolution preset (`Qqvga160x120` or `Qvga324x244`).
    pub mode: Mode,
    /// Output data bus width (`Bits8`, `Bits4`, or `Bits1`).
    pub bus_width: DataBusWidth,
    /// Enable horizontal mirror.
    pub hflip: bool,
    /// Enable vertical flip.
    pub vflip: bool,
    /// Initial test pattern mode.
    pub test_pattern: TestPattern,
}

impl SensorConfig {
    /// Default configuration: `QVGA 324x244`, 8-bit DVP, normal orientation, test pattern off.
    pub const fn new() -> Self {
        Self {
            mode: Mode::Qvga324x244,
            bus_width: DataBusWidth::Bits8,
            hflip: false,
            vflip: false,
            test_pattern: TestPattern::Off,
        }
    }
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Himax HM01B0 ultra-low-power monochrome CMOS camera sensor driver.
#[derive(Debug)]
pub struct Hm01b0<I> {
    i2c: I,
    addr: u8,
    configured: bool,
    mode: Mode,
    bus_width: DataBusWidth,
    vts: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
}

impl<I> Hm01b0<I> {
    /// Wraps an I2C bus using the default HM01B0 address (`0x24`) without bus I/O.
    pub const fn with_default_address(i2c: I) -> Self {
        Self::new(i2c, DEFAULT_ADDR)
    }

    /// Wraps an I2C bus using a custom 7-bit address without bus I/O.
    pub const fn new(i2c: I, addr: u8) -> Self {
        let default_mode = Mode::Qvga324x244;
        Self {
            i2c,
            addr,
            configured: false,
            mode: default_mode,
            bus_width: DataBusWidth::Bits8,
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

    /// Returns the configured output data bus width.
    pub const fn bus_width(&self) -> DataBusWidth {
        self.bus_width
    }

    /// Returns `true` when continuous streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active frame length in lines (`VTS`).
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

    const fn orientation_value(&self) -> u8 {
        let mut val = 0u8;
        if self.hflip {
            val |= bits::ORIENT_HFLIP;
        }
        if self.vflip {
            val |= bits::ORIENT_VFLIP;
        }
        val
    }

    fn compute_vts_for_fps(&self, fps_x10: u32) -> Result<(u16, u32)> {
        if fps_x10 == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let info = self.mode.info();
        let target_period_100ns = 100_000_000u32 / fps_x10;
        let raw_vts = target_period_100ns / info.line_time_100ns;
        let vts = if raw_vts < info.min_vts as u32 {
            info.min_vts
        } else if raw_vts > MAX_VTS as u32 {
            MAX_VTS
        } else {
            raw_vts as u16
        };
        let achieved_period = (vts as u32).saturating_mul(info.line_time_100ns);
        let achieved_fps_x10 = 100_000_000u32.checked_div(achieved_period).unwrap_or(0);
        Ok((vts, achieved_fps_x10))
    }
}

impl<I> SensorTimingInfo for Hm01b0<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let info = self.mode.info();
        // Exact pixel clock matching each mode's HTS and nominal 30.0 fps line time:
        // QVGA 324x244: 4.200 MHz, HTS = 376 -> 89.5 us/line (~30.0 fps at VTS = 372).
        // QQVGA 160x120: 1.712 MHz, HTS = 216 -> 126.2 us/line (~30.0 fps at VTS = 264).
        let pixel_rate_hz = match self.mode {
            Mode::Qvga324x244 => 4_200_000,
            Mode::Qqvga160x120 => 1_712_000,
        };
        SensorClockProfile {
            xclk_hz: pixel_rate_hz,
            pll_mult: 1,
            pll_prediv: 1,
            pll_sysdiv: 1,
            hts: info.hts,
            vts: self.vts,
            active_height: info.height,
            bpp: 8,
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

impl<I: I2c> Hm01b0<I> {
    /// Reads the 16-bit HM01B0 model identifier from `0x0000:0x0001`.
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::MODEL_ID_H)?;
        let lo = self.read_reg(reg::MODEL_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the silicon revision byte (`0x0002`).
    pub fn read_silicon_rev(&mut self) -> Result<u8> {
        self.read_reg(reg::SILICON_REV)
    }

    /// Probes the sensor and verifies `0x0000 == 0x01` and `0x0001 == 0xB0`.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues a software reset (`0x0103 = 0x00`), waits for recovery, and leaves sensor in standby.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SW_RESET, 0x00)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::MODE_SELECT, bits::MODE_STANDBY)
    }

    /// Probes, soft-resets, configures mode, bus width, manual AE, orientation, and test pattern.
    ///
    /// Leaves the sensor in standby; call [`CameraControl::stream_on`] or [`Self::trigger_one_shot`]
    /// to capture frames.
    pub fn init<D: DelayNs>(&mut self, config: &SensorConfig, delay: &mut D) -> Result<u16> {
        let id = self.probe()?;
        self.soft_reset(delay)?;

        self.bus_width = config.bus_width;
        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.write_reg(reg::BIT_CONTROL, config.bus_width.reg_value())?;
        self.configure_mode(config.mode)?;
        self.set_manual_exposure_mode()?;
        self.set_test_pattern(config.test_pattern)?;
        self.stream_off()?;
        Ok(id)
    }

    /// Configures resolution, binning, readout step, HTS/VTS, and orientation for `mode`.
    pub fn configure_mode(&mut self, mode: Mode) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.vts = info.vts_default;

        self.write_reg(reg::QVGA_WIN_EN, 0x01)?;
        self.write_reg(reg::READOUT_X, info.readout_step)?;
        self.write_reg(reg::READOUT_Y, info.readout_step)?;
        self.write_reg(reg::BINNING_MODE, info.binning_mode)?;
        self.write_u16_be(reg::LINE_LENGTH_PCK_H, info.hts)?;
        self.write_u16_be(reg::FRAME_LENGTH_LINES_H, info.vts_default)?;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_value())?;
        self.commit_group_params()?;
        self.configured = true;
        Ok(())
    }

    /// Disables internal auto-exposure (`0x2100 = 0x00`) for manual exposure and gain control.
    pub fn set_manual_exposure_mode(&mut self) -> Result<()> {
        self.write_reg(reg::AE_CTRL, 0x00)?;
        self.commit_group_params()
    }

    /// Selects a diagnostic test pattern (`Off`, `ColorBar`, or `Walking1`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg(reg::TEST_PATTERN_MODE, pattern.reg_value())?;
        self.commit_group_params()
    }

    /// Captures a bounded burst of `frame_count` (`1..=255`) frames and returns to standby.
    ///
    /// Pass `1` for single-frame ultra-low-power one-shot capture.
    pub fn trigger_n_frames(&mut self, frame_count: u8) -> Result<()> {
        if frame_count == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::PMU_PROGRAMMABLE_FRAMECNT, frame_count)?;
        self.write_reg(reg::MODE_SELECT, bits::MODE_STREAMING_N_FRAMES)?;
        self.streaming = false;
        Ok(())
    }

    /// Captures exactly one frame (`StreamingNFrames`, `frame_count = 1`) then returns to standby.
    pub fn trigger_one_shot(&mut self) -> Result<()> {
        self.trigger_n_frames(1)
    }

    /// Sets manual exposure directly in whole sensor lines, clamped to `[2, vts - EXPOSURE_MARGIN]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .max(MIN_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        self.write_u16_be(reg::INTEGRATION_H, clamped)?;
        self.commit_group_params()?;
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

    /// Reads the live 16-bit exposure line count (`0x0202:0x0203`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::INTEGRATION_H)?;
        let lo = self.read_reg(reg::INTEGRATION_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the live manual exposure converted to microseconds for the active mode.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines()?))
    }

    /// Reads the live combined analog + digital gain converted to Q8.8 multiplier.
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        let analog = self.read_reg(reg::ANALOG_GAIN)?;
        let dig_h = self.read_reg(reg::DIGITAL_GAIN_H)? & 0x03;
        let dig_l = self.read_reg(reg::DIGITAL_GAIN_L)?;
        Ok(combine_gain_q8(analog, u16::from_be_bytes([dig_h, dig_l])))
    }

    /// Reads the live `(hflip, vflip)` flags from `IMAGE_ORIENTATION` (`0x0101`).
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        let val = self.read_reg(reg::IMAGE_ORIENTATION)?;
        Ok((
            (val & bits::ORIENT_HFLIP) != 0,
            (val & bits::ORIENT_VFLIP) != 0,
        ))
    }

    /// Commits staged exposure, gain, and timing register writes via `GRP_PARAM_HOLD` (`0x0104`).
    pub fn commit_group_params(&mut self) -> Result<()> {
        self.write_reg(reg::GRP_PARAM_HOLD, bits::GRP_HOLD_COMMIT)
    }

    /// Reads one 8-bit register using 16-bit big-endian I2C addressing.
    pub fn read_reg(&mut self, addr: u16) -> Result<u8> {
        let reg_bytes = addr.to_be_bytes();
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &reg_bytes, &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit register using 16-bit big-endian I2C addressing.
    pub fn write_reg(&mut self, addr: u16, value: u8) -> Result<()> {
        let [hi, lo] = addr.to_be_bytes();
        self.i2c
            .write(self.addr, &[hi, lo, value])
            .map_err(i2c_status)
    }

    fn write_u16_be(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg(hi_reg, hi)?;
        self.write_reg(hi_reg.wrapping_add(1), lo)
    }
}

impl<I: I2c> CameraControl for Hm01b0<I> {
    fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, bits::MODE_STREAMING)?;
        self.streaming = true;
        Ok(())
    }

    fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, bits::MODE_STANDBY)?;
        self.streaming = false;
        Ok(())
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        self.write_u16_be(reg::INTEGRATION_H, lines)?;
        self.commit_group_params()?;
        Ok(lines as u32)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let (analog, digital) = split_gain_q8(gain_q8);
        let [dh, dl] = digital.to_be_bytes();
        self.write_reg(reg::ANALOG_GAIN, analog)?;
        self.write_reg(reg::DIGITAL_GAIN_H, dh & 0x03)?;
        self.write_reg(reg::DIGITAL_GAIN_L, dl)?;
        self.commit_group_params()?;
        Ok(combine_gain_q8(analog, digital))
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, achieved) = self.compute_vts_for_fps(fps_x10)?;
        self.write_u16_be(reg::FRAME_LENGTH_LINES_H, vts)?;
        self.commit_group_params()?;
        self.vts = vts;
        Ok(achieved)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_value())?;
        self.commit_group_params()
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::IMAGE_ORIENTATION, self.orientation_value())?;
        self.commit_group_params()
    }
}

impl<I: I2c> BudgetCappedExposure for Hm01b0<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Hm01b0::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Hm01b0::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Hm01b0::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Hm01b0<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Hm01b0::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.info().vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        self.write_u16_be(reg::FRAME_LENGTH_LINES_H, applied)?;
        self.commit_group_params()?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Hm01b0<I> {
    /// Async twin of [`Hm01b0::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::MODEL_ID_H).await?;
        let lo = self.read_reg_async(reg::MODEL_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Hm01b0::probe`].
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Hm01b0::soft_reset`].
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::SW_RESET, 0x00).await?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::MODE_SELECT, bits::MODE_STANDBY)
            .await
    }

    /// Async twin of [`Hm01b0::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &SensorConfig,
        delay: &mut D,
    ) -> Result<u16> {
        let id = self.probe_async().await?;
        self.soft_reset_async(delay).await?;

        self.bus_width = config.bus_width;
        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.write_reg_async(reg::BIT_CONTROL, config.bus_width.reg_value())
            .await?;
        self.configure_mode_async(config.mode).await?;
        self.set_manual_exposure_mode_async().await?;
        self.set_test_pattern_async(config.test_pattern).await?;
        self.stream_off_async().await?;
        Ok(id)
    }

    /// Async twin of [`Hm01b0::configure_mode`].
    pub async fn configure_mode_async(&mut self, mode: Mode) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.vts = info.vts_default;

        self.write_reg_async(reg::QVGA_WIN_EN, 0x01).await?;
        self.write_reg_async(reg::READOUT_X, info.readout_step)
            .await?;
        self.write_reg_async(reg::READOUT_Y, info.readout_step)
            .await?;
        self.write_reg_async(reg::BINNING_MODE, info.binning_mode)
            .await?;
        self.write_u16_be_async(reg::LINE_LENGTH_PCK_H, info.hts)
            .await?;
        self.write_u16_be_async(reg::FRAME_LENGTH_LINES_H, info.vts_default)
            .await?;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_value())
            .await?;
        self.commit_group_params_async().await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`Hm01b0::set_manual_exposure_mode`].
    pub async fn set_manual_exposure_mode_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::AE_CTRL, 0x00).await?;
        self.commit_group_params_async().await
    }

    /// Async twin of [`Hm01b0::set_test_pattern`].
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        self.write_reg_async(reg::TEST_PATTERN_MODE, pattern.reg_value())
            .await?;
        self.commit_group_params_async().await
    }

    /// Async twin of [`Hm01b0::trigger_n_frames`].
    pub async fn trigger_n_frames_async(&mut self, frame_count: u8) -> Result<()> {
        if frame_count == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::PMU_PROGRAMMABLE_FRAMECNT, frame_count)
            .await?;
        self.write_reg_async(reg::MODE_SELECT, bits::MODE_STREAMING_N_FRAMES)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`Hm01b0::trigger_one_shot`].
    pub async fn trigger_one_shot_async(&mut self) -> Result<()> {
        self.trigger_n_frames_async(1).await
    }

    /// Async twin of [`Hm01b0::set_exposure_lines`].
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let max_lines = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .max(MIN_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, max_lines);
        self.write_u16_be_async(reg::INTEGRATION_H, clamped).await?;
        self.commit_group_params_async().await?;
        Ok(clamped)
    }

    /// Async twin of [`Hm01b0::set_budget_capped_exposure_us`].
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

    /// Async twin of [`Hm01b0::read_exposure_lines`].
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::INTEGRATION_H).await?;
        let lo = self.read_reg_async(reg::INTEGRATION_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Hm01b0::read_exposure_us`].
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines_async().await?))
    }

    /// Async twin of [`Hm01b0::read_gain_q8`].
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        let analog = self.read_reg_async(reg::ANALOG_GAIN).await?;
        let dig_h = self.read_reg_async(reg::DIGITAL_GAIN_H).await? & 0x03;
        let dig_l = self.read_reg_async(reg::DIGITAL_GAIN_L).await?;
        Ok(combine_gain_q8(analog, u16::from_be_bytes([dig_h, dig_l])))
    }

    /// Async twin of [`Hm01b0::read_flips`].
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        let val = self.read_reg_async(reg::IMAGE_ORIENTATION).await?;
        Ok((
            (val & bits::ORIENT_HFLIP) != 0,
            (val & bits::ORIENT_VFLIP) != 0,
        ))
    }

    /// Async twin of [`Hm01b0::commit_group_params`].
    pub async fn commit_group_params_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::GRP_PARAM_HOLD, bits::GRP_HOLD_COMMIT)
            .await
    }

    /// Async twin of [`Hm01b0::read_reg`].
    pub async fn read_reg_async(&mut self, addr: u16) -> Result<u8> {
        let reg_bytes = addr.to_be_bytes();
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &reg_bytes, &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`Hm01b0::write_reg`].
    pub async fn write_reg_async(&mut self, addr: u16, value: u8) -> Result<()> {
        let [hi, lo] = addr.to_be_bytes();
        self.i2c
            .write(self.addr, &[hi, lo, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_u16_be_async(&mut self, hi_reg: u16, value: u16) -> Result<()> {
        let [hi, lo] = value.to_be_bytes();
        self.write_reg_async(hi_reg, hi).await?;
        self.write_reg_async(hi_reg.wrapping_add(1), lo).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Hm01b0<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE_SELECT, bits::MODE_STREAMING)
            .await?;
        self.streaming = true;
        Ok(())
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::MODE_SELECT, bits::MODE_STANDBY)
            .await?;
        self.streaming = false;
        Ok(())
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        self.write_u16_be_async(reg::INTEGRATION_H, lines).await?;
        self.commit_group_params_async().await?;
        Ok(lines as u32)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let (analog, digital) = split_gain_q8(gain_q8);
        let [dh, dl] = digital.to_be_bytes();
        self.write_reg_async(reg::ANALOG_GAIN, analog).await?;
        self.write_reg_async(reg::DIGITAL_GAIN_H, dh & 0x03).await?;
        self.write_reg_async(reg::DIGITAL_GAIN_L, dl).await?;
        self.commit_group_params_async().await?;
        Ok(combine_gain_q8(analog, digital))
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, achieved) = self.compute_vts_for_fps(fps_x10)?;
        self.write_u16_be_async(reg::FRAME_LENGTH_LINES_H, vts)
            .await?;
        self.commit_group_params_async().await?;
        self.vts = vts;
        Ok(achieved)
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_value())
            .await?;
        self.commit_group_params_async().await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::IMAGE_ORIENTATION, self.orientation_value())
            .await?;
        self.commit_group_params_async().await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Hm01b0<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Hm01b0::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Hm01b0::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Hm01b0::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Hm01b0<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Hm01b0::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.info().vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        self.write_u16_be_async(reg::FRAME_LENGTH_LINES_H, applied)
            .await?;
        self.commit_group_params_async().await?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_both_modes() {
        for mode in [Mode::Qqvga160x120, Mode::Qvga324x244] {
            let info = mode.info();
            let vts = info.vts_default;
            let period_us = info.frame_period_us(vts);
            assert!((33_200..=33_400).contains(&period_us));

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

            // Under-budget request passes through untouched.
            let small_lines = info.budget_capped_exposure_lines(vts, 8_000, guard_us);
            assert_eq!(small_lines, info.exposure_us_to_lines(8_000, vts));

            // Guard larger than frame period clamps cleanly to MIN_EXPOSURE_LINES.
            assert_eq!(
                info.budget_capped_exposure_lines(vts, 10_000, period_us + 500),
                MIN_EXPOSURE_LINES
            );
            // Degenerate tiny VTS stays safe.
            assert_eq!(
                info.budget_capped_exposure_lines(2, 10_000, 0),
                MIN_EXPOSURE_LINES
            );
        }
    }
}
