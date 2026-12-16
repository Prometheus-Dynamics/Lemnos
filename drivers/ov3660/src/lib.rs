//! `#![no_std]` driver for the OmniVision OV3660 3-megapixel DVP / MIPI CMOS image sensor.
//!
//! Register map (`0x3008` system control, `0x300A`/`0x300B` chip ID, `0x3500..=0x350B` manual
//! exposure and gain, `0x3800..=0x3821` timing/window/flip/mirror, `0x4300`/`0x501F` format mux,
//! and `0x503D` color bar test pattern) follows the OmniVision OV3660 datasheet and open-source
//! SCCB sensor register definitions.
//!
//! Status: `untested on board` (verified with a stateful 16-bit SCCB I2C mock and RV32IMC LTO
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

/// Default 7-bit I2C / SCCB slave address of the OV3660 (`0x3C`; 8-bit write `0x78`).
pub const DEFAULT_ADDR: u8 = 0x3C;

/// Expected chip ID high byte (`0x300A` = `0x36`).
pub const CHIP_ID_HIGH: u8 = 0x36;

/// Expected chip ID low byte (`0x300B` = `0x60`).
pub const CHIP_ID_LOW: u8 = 0x60;

/// Combined 16-bit expected chip identifier (`0x3660`).
pub const CHIP_ID: u16 = 0x3660;

/// Full native array width in pixels (QXGA).
pub const FULL_WIDTH: u16 = 2048;

/// Full native array height in pixels (QXGA).
pub const FULL_HEIGHT: u16 = 1536;

/// Minimum manual exposure in whole sensor lines.
pub const MIN_EXPOSURE_LINES: u16 = 1;

/// Required margin between `VTS` and maximum exposure in whole lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Maximum 16-bit whole-line exposure count (20-bit register with 4 fractional bits).
pub const MAX_EXPOSURE_LINES: u16 = 0xFFF0;

/// Unity 10-bit gain code (`0x0010` = `1.0x` in Q4 format).
pub const GAIN_CODE_UNITY: u16 = 0x0010;

/// Maximum 10-bit gain code (`0x03FF` = `~63.9x` in Q4 format).
pub const GAIN_CODE_MAX: u16 = 0x03FF;

/// Post-software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Maximum 16-bit VTS value.
const MAX_VTS: u16 = 0x7FFF;

/// OV3660 16-bit SCCB register addresses.
pub mod reg {
    /// System control 0 (`bit 7` = software reset, `bit 6` = software standby).
    pub const SYSTEM_CTROL0: u16 = 0x3008;
    /// Chip ID high byte (`0x36`).
    pub const CHIP_ID_H: u16 = 0x300A;
    /// Chip ID low byte (`0x60`).
    pub const CHIP_ID_L: u16 = 0x300B;
    /// DVP pad output enable 0 (VSYNC, HREF, PCLK, D[9:6]).
    pub const PAD_OUTPUT_ENABLE0: u16 = 0x3017;
    /// DVP pad output enable 1 (D[5:0]).
    pub const PAD_OUTPUT_ENABLE1: u16 = 0x3018;
    /// System clock / MIPI-DVP interface selector.
    pub const SYSTEM_ROOT_DIVIDER: u16 = 0x3108;

    /// Manual 20-bit exposure bits `[19:16]` (bits `[3:0]`).
    pub const AEC_EXPOSURE_2: u16 = 0x3500;
    /// Manual 20-bit exposure bits `[15:8]`.
    pub const AEC_EXPOSURE_1: u16 = 0x3501;
    /// Manual 20-bit exposure bits `[7:0]` (bits `[3:0]` = 1/16 line fraction).
    pub const AEC_EXPOSURE_0: u16 = 0x3502;
    /// AEC/AGC manual control (`0x03` = both manual).
    pub const AEC_MANUAL: u16 = 0x3503;
    /// Manual 10-bit gain high byte (bits `[1:0]`).
    pub const AEC_GAIN_H: u16 = 0x350A;
    /// Manual 10-bit gain low byte (bits `[7:0]`).
    pub const AEC_GAIN_L: u16 = 0x350B;

    /// Array horizontal start high byte.
    pub const TIMING_HS_H: u16 = 0x3800;
    /// Array horizontal start low byte.
    pub const TIMING_HS_L: u16 = 0x3801;
    /// Array vertical start high byte.
    pub const TIMING_VS_H: u16 = 0x3802;
    /// Array vertical start low byte.
    pub const TIMING_VS_L: u16 = 0x3803;
    /// Array horizontal end high byte.
    pub const TIMING_HW_H: u16 = 0x3804;
    /// Array horizontal end low byte.
    pub const TIMING_HW_L: u16 = 0x3805;
    /// Array vertical end high byte.
    pub const TIMING_VH_H: u16 = 0x3806;
    /// Array vertical end low byte.
    pub const TIMING_VH_L: u16 = 0x3807;
    /// Output active width high byte (`DVPHO`).
    pub const TIMING_DVPHO_H: u16 = 0x3808;
    /// Output active width low byte (`DVPHO`).
    pub const TIMING_DVPHO_L: u16 = 0x3809;
    /// Output active height high byte (`DVPVO`).
    pub const TIMING_DVPVO_H: u16 = 0x380A;
    /// Output active height low byte (`DVPVO`).
    pub const TIMING_DVPVO_L: u16 = 0x380B;
    /// Total horizontal line length high byte (`HTS`).
    pub const TIMING_HTS_H: u16 = 0x380C;
    /// Total horizontal line length low byte (`HTS`).
    pub const TIMING_HTS_L: u16 = 0x380D;
    /// Total vertical frame length high byte (`VTS`).
    pub const TIMING_VTS_H: u16 = 0x380E;
    /// Total vertical frame length low byte (`VTS`).
    pub const TIMING_VTS_L: u16 = 0x380F;
    /// ISP horizontal offset high byte.
    pub const TIMING_HOFFSET_H: u16 = 0x3810;
    /// ISP horizontal offset low byte.
    pub const TIMING_HOFFSET_L: u16 = 0x3811;
    /// ISP vertical offset high byte.
    pub const TIMING_VOFFSET_H: u16 = 0x3812;
    /// ISP vertical offset low byte.
    pub const TIMING_VOFFSET_L: u16 = 0x3813;
    /// Horizontal subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_X_INC: u16 = 0x3814;
    /// Vertical subsampling increment (`0x11` = 1x, `0x31` = 2x).
    pub const TIMING_Y_INC: u16 = 0x3815;
    /// Timing control 20 (vertical flip + vertical binning).
    pub const TIMING_TC_REG20: u16 = 0x3820;
    /// Timing control 21 (horizontal mirror + horizontal binning).
    pub const TIMING_TC_REG21: u16 = 0x3821;

    /// Frame control 02 (`0x00` = normal output, `0x0F` = freeze/mute).
    pub const FRAME_CTRL02: u16 = 0x4202;
    /// Output format formatter (`0x32` UYVY, `0x30` YUYV, `0x61` RGB565, `0xF8` RAW8).
    pub const FORMAT_CONTROL00: u16 = 0x4300;
    /// MIPI CSI-2 control 00 (`bit 5` = gate clock in LP-11, `bit 2` = idle LP-11).
    pub const MIPI_CTRL00: u16 = 0x4800;
    /// ISP control 00 (scaling/DSP enable).
    pub const ISP_CTRL00: u16 = 0x5000;
    /// ISP control 01 (scaling enable bit 5).
    pub const ISP_CTRL01: u16 = 0x5001;
    /// ISP format mux (`0x00` YUV, `0x01` RGB, `0x03` RAW).
    pub const ISP_FORMAT_MUX: u16 = 0x501F;
    /// Pre-ISP test pattern register (`0x80` = 8-bar color bar, `0x00` = off).
    pub const PRE_ISP_TEST_SETTING: u16 = 0x503D;
}

/// OV3660 control register bit masks and constants.
pub mod bits {
    /// `SYSTEM_CTROL0`: Software reset command (`0x82`).
    pub const SYS_SOFT_RESET: u8 = 0x82;
    /// `SYSTEM_CTROL0`: Software standby (`0x42`).
    pub const SYS_STANDBY: u8 = 0x42;
    /// `SYSTEM_CTROL0`: Active streaming (`0x02`).
    pub const SYS_STREAM_ON: u8 = 0x02;

    /// `AEC_MANUAL`: Manual AEC (`bit 0`) and manual AGC (`bit 1`).
    pub const AEC_AGC_MANUAL: u8 = 0x03;

    /// `TIMING_TC_REG20`: Vertical flip enable (sensor + ISP bits `[2:1]`).
    pub const TC20_VFLIP: u8 = 0x06;
    /// `TIMING_TC_REG20`: Vertical binning enable (`bit 0`).
    pub const TC20_VBIN: u8 = 0x01;
    /// `TIMING_TC_REG21`: Horizontal mirror enable (sensor + ISP bits `[2:1]`).
    pub const TC21_HFLIP: u8 = 0x06;
    /// `TIMING_TC_REG21`: Horizontal binning enable (`bit 0`).
    pub const TC21_HBIN: u8 = 0x01;

    /// `PRE_ISP_TEST_SETTING`: Standard 8-bar color bar test pattern enable.
    pub const TEST_COLORBAR_ENABLE: u8 = 0x80;

    /// `PAD_OUTPUT_ENABLE0`: Enable DVP sync/clock/high-data pads.
    pub const DVP_PAD_EN0: u8 = 0xFF;
    /// `PAD_OUTPUT_ENABLE1`: Enable DVP low-data pads.
    pub const DVP_PAD_EN1: u8 = 0xFC;
    /// `MIPI_CTRL00`: Active free-running/gated MIPI clock mode.
    pub const MIPI_ACTIVE: u8 = 0x24;
    /// `MIPI_CTRL00`: MIPI standby / clock gated.
    pub const MIPI_STANDBY: u8 = 0x25;
}

/// Output pixel bus interface used by the OV3660.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputBus {
    /// Parallel 8-bit DVP interface.
    Dvp,
    /// 1-lane MIPI CSI-2 interface.
    Mipi1Lane,
}

/// Output pixel format programmed into `FORMAT_CONTROL00` (`0x4300`) and `ISP_FORMAT_MUX` (`0x501F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 16-bit YUV 4:2:2 `UYVY`.
    Uyvy,
    /// 16-bit YUV 4:2:2 `YUYV`.
    Yuyv,
    /// 16-bit `RGB565`.
    Rgb565,
    /// 8-bit raw Bayer `RAW8`.
    Raw8,
}

impl PixelFormat {
    /// Returns `(FORMAT_CONTROL00, ISP_FORMAT_MUX)` register values for `self`.
    pub const fn reg_pair(self) -> (u8, u8) {
        match self {
            Self::Uyvy => (0x32, 0x00),
            Self::Yuyv => (0x30, 0x00),
            Self::Rgb565 => (0x61, 0x01),
            Self::Raw8 => (0xF8, 0x03),
        }
    }
}

/// Resolution presets supported by the OV3660 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `320 x 240` QVGA (2x2 binned + ISP scaled, nominal 30 fps).
    Qvga320x240,
    /// `640 x 480` VGA (2x2 binned + ISP scaled, nominal 30 fps).
    Vga640x480,
    /// `1024 x 768` XGA (2x2 binned, nominal 30 fps).
    Xga1024x768,
    /// `2048 x 1536` QXGA (full 3MP frame, nominal 15 fps).
    Qxga2048x1536,
}

/// Static window, subsampling, and timing descriptors for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Output active width in pixels (`DVPHO`).
    pub width: u16,
    /// Output active height in lines (`DVPVO`).
    pub height: u16,
    /// Array horizontal start (`TIMING_HS`).
    pub hs: u16,
    /// Array vertical start (`TIMING_VS`).
    pub vs: u16,
    /// Array horizontal end (`TIMING_HW`).
    pub hw: u16,
    /// Array vertical end (`TIMING_VH`).
    pub vh: u16,
    /// Total horizontal pixel clocks per line (`HTS`).
    pub hts: u16,
    /// Default total vertical lines per frame (`VTS`).
    pub vts_default: u16,
    /// Minimum valid VTS (`height + 24`).
    pub min_vts: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`300` = `30.0 fps`).
    pub nominal_fps_x10: u32,
    /// Horizontal subsampling increment (`0x3814`).
    pub x_inc: u8,
    /// Vertical subsampling increment (`0x3815`).
    pub y_inc: u8,
    /// Enables 2x2 sensor binning in `TIMING_TC_REG20`/`21` bit 0.
    pub binned: bool,
    /// Enables ISP scaler (`ISP_CTRL01.bit5`) when output differs from binned array size.
    pub scaled: bool,
}

impl ModeInfo {
    /// Converts `exposure_us` to whole sensor lines clamped to `[1, vts - 4]`.
    pub const fn exposure_us_to_lines(self, exposure_us: u32, vts: u16) -> u16 {
        let clamped_us = if exposure_us > 1_000_000 {
            1_000_000
        } else {
            exposure_us
        };
        let num = clamped_us * 10 + (self.line_time_100ns / 2);
        let lines = num / self.line_time_100ns;
        let max_vts = if vts > 4 { vts - 4 } else { MIN_EXPOSURE_LINES };
        let max_lines = if max_vts > MAX_EXPOSURE_LINES {
            MAX_EXPOSURE_LINES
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
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `MAX_EXPOSURE_LINES`.
    ///
    /// Guarantees the returned line count is in `MIN_EXPOSURE_LINES..=min(vts - 4, MAX_EXPOSURE_LINES)`
    /// and never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_capped = if hw_sub > MAX_EXPOSURE_LINES {
            MAX_EXPOSURE_LINES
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
        if lines > MIN_EXPOSURE_LINES && self.lines_to_exposure_us(lines) > budget_us {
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
    let vga = Mode::Vga640x480.info();
    let xga = Mode::Xga1024x768.info();
    let qxga = Mode::Qxga2048x1536.info();
    assert!(qvga.frame_period_us(qvga.vts_default) > 33_000);
    assert!(
        qvga.max_exposure_us(qvga.vts_default, 500) <= qvga.frame_period_us(qvga.vts_default) - 500
    );
    assert!(vga.frame_period_us(vga.vts_default) > 33_000);
    assert!(
        vga.max_exposure_us(vga.vts_default, 500) <= vga.frame_period_us(vga.vts_default) - 500
    );
    assert!(
        vga.budget_capped_exposure_lines(vga.vts_default, u32::MAX, 0)
            <= vga.vts_default - EXPOSURE_MARGIN
    );
    assert!(xga.frame_period_us(xga.vts_default) > 33_000);
    assert!(
        xga.max_exposure_us(xga.vts_default, 500) <= xga.frame_period_us(xga.vts_default) - 500
    );
    assert!(qxga.frame_period_us(qxga.vts_default) > 66_000);
    assert!(
        qxga.max_exposure_us(qxga.vts_default, 500) <= qxga.frame_period_us(qxga.vts_default) - 500
    );
    assert!(
        qxga.budget_capped_exposure_lines(qxga.vts_default, u32::MAX, 0)
            <= qxga.vts_default - EXPOSURE_MARGIN
    );
};

impl Mode {
    /// Returns static window and timing descriptors for `self`.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hs: 0,
                vs: 0,
                hw: 2079,
                vh: 1547,
                hts: 1900,
                vts_default: 984,
                min_vts: 264,
                line_time_100ns: 339, // 984 * 33.9 us = 33.36 ms (~30.0 fps)
                nominal_fps_x10: 300,
                x_inc: 0x31,
                y_inc: 0x31,
                binned: true,
                scaled: true,
            },
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hs: 0,
                vs: 0,
                hw: 2079,
                vh: 1547,
                hts: 1900,
                vts_default: 984,
                min_vts: 504,
                line_time_100ns: 339,
                nominal_fps_x10: 300,
                x_inc: 0x31,
                y_inc: 0x31,
                binned: true,
                scaled: true,
            },
            Self::Xga1024x768 => ModeInfo {
                width: 1024,
                height: 768,
                hs: 0,
                vs: 0,
                hw: 2079,
                vh: 1547,
                hts: 1900,
                vts_default: 984,
                min_vts: 792,
                line_time_100ns: 339,
                nominal_fps_x10: 300,
                x_inc: 0x31,
                y_inc: 0x31,
                binned: true,
                scaled: false,
            },
            Self::Qxga2048x1536 => ModeInfo {
                width: 2048,
                height: 1536,
                hs: 0,
                vs: 0,
                hw: 2079,
                vh: 1547,
                hts: 2300,
                vts_default: 1568,
                min_vts: 1560,
                line_time_100ns: 425, // 1568 * 42.5 us = 66.64 ms (~15.0 fps)
                nominal_fps_x10: 150,
                x_inc: 0x11,
                y_inc: 0x11,
                binned: false,
                scaled: false,
            },
        }
    }
}

/// Converts a Q8.8 fixed-point gain multiplier (`256` = `1.0x`) to the OV3660 10-bit Q4 gain code.
pub const fn gain_q8_to_code(gain_q8: u16) -> u16 {
    let scaled = gain_q8 >> 4;
    if scaled < GAIN_CODE_UNITY {
        GAIN_CODE_UNITY
    } else if scaled > GAIN_CODE_MAX {
        GAIN_CODE_MAX
    } else {
        scaled
    }
}

/// Converts an OV3660 10-bit Q4 gain code (`0x0010` = `1.0x`) back to Q8.8 fixed-point gain.
pub const fn code_to_gain_q8(code: u16) -> u16 {
    (code & GAIN_CODE_MAX).saturating_mul(16)
}

/// Configuration parameters for [`Ov3660::init`] / [`Ov3660::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Resolution preset (`QVGA`, `VGA`, `XGA`, or `QXGA`).
    pub mode: Mode,
    /// Output pixel format (`UYVY`, `YUYV`, `RGB565`, or `RAW8`).
    pub format: PixelFormat,
    /// Pixel output bus (`Dvp` or `Mipi1Lane`).
    pub bus: OutputBus,
    /// Enable horizontal mirror.
    pub hflip: bool,
    /// Enable vertical flip.
    pub vflip: bool,
    /// Enable 8-bar color bar test pattern (`0x503D`).
    pub colorbar: bool,
}

impl SensorConfig {
    /// Default configuration: `VGA 640x480`, `RGB565`, DVP bus, normal orientation, no colorbar.
    pub const fn new() -> Self {
        Self {
            mode: Mode::Vga640x480,
            format: PixelFormat::Rgb565,
            bus: OutputBus::Dvp,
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

/// OmniVision OV3660 3MP CMOS camera sensor driver.
#[derive(Debug)]
pub struct Ov3660<I> {
    i2c: I,
    addr: u8,
    configured: bool,
    mode: Mode,
    format: PixelFormat,
    bus: OutputBus,
    vts: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
}

impl<I> Ov3660<I> {
    /// Wraps an I2C bus using the default OV3660 SCCB address (`0x3C`) without bus I/O.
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
            bus: OutputBus::Dvp,
            vts: default_mode.info().vts_default,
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

    /// Returns the active pixel output bus.
    pub const fn bus(&self) -> OutputBus {
        self.bus
    }

    /// Returns `true` when streaming is enabled.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the active vertical total size (`VTS`) in lines.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the active frame period in microseconds.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.info().frame_period_us(self.vts)
    }

    /// Returns the maximum safe exposure in microseconds that fits within the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.info().max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Releases the underlying I2C bus handle.
    pub fn free(self) -> I {
        self.i2c
    }

    const fn tc20_value(&self) -> u8 {
        let mut val = if self.mode.info().binned {
            bits::TC20_VBIN
        } else {
            0
        };
        if self.vflip {
            val |= bits::TC20_VFLIP;
        }
        val
    }

    const fn tc21_value(&self) -> u8 {
        let mut val = if self.mode.info().binned {
            bits::TC21_HBIN
        } else {
            0
        };
        if self.hflip {
            val |= bits::TC21_HFLIP;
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

impl<I> SensorTimingInfo for Ov3660<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let info = self.mode.info();
        // Exact integer PLL ratios at 24 MHz XCLK matching each mode's HTS and nominal frame rate:
        // QVGA/VGA/XGA: 24 MHz * 14 / (2 * 3) = 56 MHz, HTS = 1900 -> 33.9 us/line (~30.0 fps).
        // QXGA:         24 MHz * 9  / (2 * 2) = 54 MHz, HTS = 2300 -> 42.6 us/line (~15.0 fps).
        let (pll_mult, pll_prediv, pll_sysdiv) = match self.mode {
            Mode::Qvga320x240 | Mode::Vga640x480 | Mode::Xga1024x768 => (14, 2, 3),
            Mode::Qxga2048x1536 => (9, 2, 2),
        };
        let bpp = match self.format {
            PixelFormat::Uyvy | PixelFormat::Yuyv | PixelFormat::Rgb565 => 16,
            PixelFormat::Raw8 => 8,
        };
        SensorClockProfile {
            xclk_hz: 24_000_000,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: info.hts,
            vts: self.vts,
            active_height: info.height,
            bpp,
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

impl<I: I2c> Ov3660<I> {
    /// Reads the 16-bit OV3660 chip identifier from `0x300A:0x300B`.
    pub fn read_chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_H)?;
        let lo = self.read_reg(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes the sensor and verifies `0x300A == 0x36` and `0x300B == 0x60`.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.read_chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Issues a software reset via `0x3008 = 0x82`, waits for recovery, and leaves sensor in standby.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SYSTEM_CTROL0, bits::SYS_SOFT_RESET)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.write_reg(reg::SYSTEM_CTROL0, bits::SYS_STANDBY)
    }

    /// Probes, soft-resets, configures mode, format, bus pads, manual AEC/AGC, flips, and colorbar.
    ///
    /// Leaves the sensor in standby; call [`CameraControl::stream_on`] to start frame output.
    pub fn init<D: DelayNs>(&mut self, config: &SensorConfig, delay: &mut D) -> Result<u16> {
        let id = self.probe()?;
        self.soft_reset(delay)?;

        self.bus = config.bus;
        self.hflip = config.hflip;
        self.vflip = config.vflip;

        match self.bus {
            OutputBus::Dvp => {
                self.write_reg(reg::PAD_OUTPUT_ENABLE0, bits::DVP_PAD_EN0)?;
                self.write_reg(reg::PAD_OUTPUT_ENABLE1, bits::DVP_PAD_EN1)?;
                self.write_reg(reg::MIPI_CTRL00, bits::MIPI_STANDBY)?;
            }
            OutputBus::Mipi1Lane => {
                self.write_reg(reg::PAD_OUTPUT_ENABLE0, 0x00)?;
                self.write_reg(reg::PAD_OUTPUT_ENABLE1, 0x00)?;
                self.write_reg(reg::MIPI_CTRL00, bits::MIPI_STANDBY)?;
            }
        }

        self.configure_mode(config.mode, config.format)?;
        self.set_manual_exposure_mode()?;
        self.set_colorbar(config.colorbar)?;
        self.stream_off()?;
        Ok(id)
    }

    /// Programs timing window, subsampling, scaler, flips, and pixel format for `(mode, format)`.
    pub fn configure_mode(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;

        self.write_u16_be(reg::TIMING_HS_H, info.hs)?;
        self.write_u16_be(reg::TIMING_VS_H, info.vs)?;
        self.write_u16_be(reg::TIMING_HW_H, info.hw)?;
        self.write_u16_be(reg::TIMING_VH_H, info.vh)?;
        self.write_u16_be(reg::TIMING_DVPHO_H, info.width)?;
        self.write_u16_be(reg::TIMING_DVPVO_H, info.height)?;
        self.write_u16_be(reg::TIMING_HTS_H, info.hts)?;
        self.write_u16_be(reg::TIMING_VTS_H, info.vts_default)?;
        self.write_u16_be(reg::TIMING_HOFFSET_H, 16)?;
        self.write_u16_be(reg::TIMING_VOFFSET_H, 6)?;
        self.write_reg(reg::TIMING_X_INC, info.x_inc)?;
        self.write_reg(reg::TIMING_Y_INC, info.y_inc)?;
        self.write_reg(reg::TIMING_TC_REG20, self.tc20_value())?;
        self.write_reg(reg::TIMING_TC_REG21, self.tc21_value())?;

        self.write_reg(reg::ISP_CTRL00, 0xA7)?;
        self.write_reg(reg::ISP_CTRL01, if info.scaled { 0xA3 } else { 0x83 })?;

        let (fmt_ctrl, fmt_mux) = format.reg_pair();
        self.write_reg(reg::FORMAT_CONTROL00, fmt_ctrl)?;
        self.write_reg(reg::ISP_FORMAT_MUX, fmt_mux)?;
        self.configured = true;
        Ok(())
    }

    /// Switches AEC and AGC to manual control (`0x3503 = 0x03`).
    pub fn set_manual_exposure_mode(&mut self) -> Result<()> {
        self.write_reg(reg::AEC_MANUAL, bits::AEC_AGC_MANUAL)
    }

    /// Enables or disables the 8-bar color bar test pattern (`0x503D`).
    pub fn set_colorbar(&mut self, enable: bool) -> Result<()> {
        self.write_reg(
            reg::PRE_ISP_TEST_SETTING,
            if enable {
                bits::TEST_COLORBAR_ENABLE
            } else {
                0x00
            },
        )
    }

    /// Reads the live 20-bit exposure register (`0x3500..=0x3502`) as whole lines (`raw >> 4`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        let e2 = (self.read_reg(reg::AEC_EXPOSURE_2)? & 0x0F) as u32;
        let e1 = self.read_reg(reg::AEC_EXPOSURE_1)? as u32;
        let e0 = self.read_reg(reg::AEC_EXPOSURE_0)? as u32;
        let raw20 = (e2 << 16) | (e1 << 8) | e0;
        Ok((raw20 >> 4) as u16)
    }

    /// Reads the live manual exposure converted to microseconds for the active mode.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines()?))
    }

    /// Writes manual exposure in whole lines, clamped to
    /// `[MIN_EXPOSURE_LINES, min(vts - EXPOSURE_MARGIN, MAX_EXPOSURE_LINES)]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let hw_max = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, hw_max);
        let raw20 = (clamped as u32) << 4;
        self.write_reg(reg::AEC_EXPOSURE_2, ((raw20 >> 16) & 0x0F) as u8)?;
        self.write_reg(reg::AEC_EXPOSURE_1, ((raw20 >> 8) & 0xFF) as u8)?;
        self.write_reg(reg::AEC_EXPOSURE_0, (raw20 & 0xFF) as u8)?;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, strictly capped to fit inside the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin, returning whole
    /// lines written.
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

    /// Reads the live 10-bit gain register (`0x350A..=0x350B`) converted to Q8.8 multiplier.
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::AEC_GAIN_H)? & 0x03;
        let lo = self.read_reg(reg::AEC_GAIN_L)?;
        Ok(code_to_gain_q8(u16::from_be_bytes([hi, lo])))
    }

    /// Reads the live `(hflip, vflip)` flags from `0x3821` and `0x3820`.
    pub fn read_flips(&mut self) -> Result<(bool, bool)> {
        let tc20 = self.read_reg(reg::TIMING_TC_REG20)?;
        let tc21 = self.read_reg(reg::TIMING_TC_REG21)?;
        Ok((
            (tc21 & bits::TC21_HFLIP) == bits::TC21_HFLIP,
            (tc20 & bits::TC20_VFLIP) == bits::TC20_VFLIP,
        ))
    }

    /// Reads one 8-bit register using 16-bit big-endian SCCB addressing.
    pub fn read_reg(&mut self, addr: u16) -> Result<u8> {
        let reg_bytes = addr.to_be_bytes();
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &reg_bytes, &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit register using 16-bit big-endian SCCB addressing (`[reg_hi, reg_lo, val]`).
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

impl<I: I2c> CameraControl for Ov3660<I> {
    fn stream_on(&mut self) -> Result<()> {
        if self.bus == OutputBus::Mipi1Lane {
            self.write_reg(reg::MIPI_CTRL00, bits::MIPI_ACTIVE)?;
        }
        self.write_reg(reg::FRAME_CTRL02, 0x00)?;
        self.write_reg(reg::SYSTEM_CTROL0, bits::SYS_STREAM_ON)?;
        self.streaming = true;
        Ok(())
    }

    fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::SYSTEM_CTROL0, bits::SYS_STANDBY)?;
        if self.bus == OutputBus::Mipi1Lane {
            self.write_reg(reg::MIPI_CTRL00, bits::MIPI_STANDBY)?;
        }
        self.streaming = false;
        Ok(())
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let raw20 = (lines as u32) << 4;
        self.write_reg(reg::AEC_EXPOSURE_2, ((raw20 >> 16) & 0x0F) as u8)?;
        self.write_reg(reg::AEC_EXPOSURE_1, ((raw20 >> 8) & 0xFF) as u8)?;
        self.write_reg(reg::AEC_EXPOSURE_0, (raw20 & 0xFF) as u8)?;
        Ok(lines as u32)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        let [hi, lo] = code.to_be_bytes();
        self.write_reg(reg::AEC_GAIN_H, hi & 0x03)?;
        self.write_reg(reg::AEC_GAIN_L, lo)?;
        Ok(code)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, achieved) = self.compute_vts_for_fps(fps_x10)?;
        self.write_u16_be(reg::TIMING_VTS_H, vts)?;
        self.vts = vts;
        Ok(achieved)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg(reg::TIMING_TC_REG21, self.tc21_value())
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg(reg::TIMING_TC_REG20, self.tc20_value())
    }
}

impl<I: I2c> BudgetCappedExposure for Ov3660<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov3660::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov3660::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov3660::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Ov3660<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov3660::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.info().vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        self.write_u16_be(reg::TIMING_VTS_H, applied)?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov3660<I> {
    /// Async twin of [`Ov3660::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_H).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Ov3660::probe`].
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Ov3660::soft_reset`].
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::SYSTEM_CTROL0, bits::SYS_SOFT_RESET)
            .await?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.write_reg_async(reg::SYSTEM_CTROL0, bits::SYS_STANDBY)
            .await
    }

    /// Async twin of [`Ov3660::init`].
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: &SensorConfig,
        delay: &mut D,
    ) -> Result<u16> {
        let id = self.probe_async().await?;
        self.soft_reset_async(delay).await?;

        self.bus = config.bus;
        self.hflip = config.hflip;
        self.vflip = config.vflip;

        match self.bus {
            OutputBus::Dvp => {
                self.write_reg_async(reg::PAD_OUTPUT_ENABLE0, bits::DVP_PAD_EN0)
                    .await?;
                self.write_reg_async(reg::PAD_OUTPUT_ENABLE1, bits::DVP_PAD_EN1)
                    .await?;
                self.write_reg_async(reg::MIPI_CTRL00, bits::MIPI_STANDBY)
                    .await?;
            }
            OutputBus::Mipi1Lane => {
                self.write_reg_async(reg::PAD_OUTPUT_ENABLE0, 0x00).await?;
                self.write_reg_async(reg::PAD_OUTPUT_ENABLE1, 0x00).await?;
                self.write_reg_async(reg::MIPI_CTRL00, bits::MIPI_STANDBY)
                    .await?;
            }
        }

        self.configure_mode_async(config.mode, config.format)
            .await?;
        self.set_manual_exposure_mode_async().await?;
        self.set_colorbar_async(config.colorbar).await?;
        self.stream_off_async().await?;
        Ok(id)
    }

    /// Async twin of [`Ov3660::configure_mode`].
    pub async fn configure_mode_async(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;

        self.write_u16_be_async(reg::TIMING_HS_H, info.hs).await?;
        self.write_u16_be_async(reg::TIMING_VS_H, info.vs).await?;
        self.write_u16_be_async(reg::TIMING_HW_H, info.hw).await?;
        self.write_u16_be_async(reg::TIMING_VH_H, info.vh).await?;
        self.write_u16_be_async(reg::TIMING_DVPHO_H, info.width)
            .await?;
        self.write_u16_be_async(reg::TIMING_DVPVO_H, info.height)
            .await?;
        self.write_u16_be_async(reg::TIMING_HTS_H, info.hts).await?;
        self.write_u16_be_async(reg::TIMING_VTS_H, info.vts_default)
            .await?;
        self.write_u16_be_async(reg::TIMING_HOFFSET_H, 16).await?;
        self.write_u16_be_async(reg::TIMING_VOFFSET_H, 6).await?;
        self.write_reg_async(reg::TIMING_X_INC, info.x_inc).await?;
        self.write_reg_async(reg::TIMING_Y_INC, info.y_inc).await?;
        self.write_reg_async(reg::TIMING_TC_REG20, self.tc20_value())
            .await?;
        self.write_reg_async(reg::TIMING_TC_REG21, self.tc21_value())
            .await?;

        self.write_reg_async(reg::ISP_CTRL00, 0xA7).await?;
        self.write_reg_async(reg::ISP_CTRL01, if info.scaled { 0xA3 } else { 0x83 })
            .await?;

        let (fmt_ctrl, fmt_mux) = format.reg_pair();
        self.write_reg_async(reg::FORMAT_CONTROL00, fmt_ctrl)
            .await?;
        self.write_reg_async(reg::ISP_FORMAT_MUX, fmt_mux).await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`Ov3660::set_manual_exposure_mode`].
    pub async fn set_manual_exposure_mode_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::AEC_MANUAL, bits::AEC_AGC_MANUAL)
            .await
    }

    /// Async twin of [`Ov3660::set_colorbar`].
    pub async fn set_colorbar_async(&mut self, enable: bool) -> Result<()> {
        self.write_reg_async(
            reg::PRE_ISP_TEST_SETTING,
            if enable {
                bits::TEST_COLORBAR_ENABLE
            } else {
                0x00
            },
        )
        .await
    }

    /// Async twin of [`Ov3660::read_exposure_lines`].
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        let e2 = (self.read_reg_async(reg::AEC_EXPOSURE_2).await? & 0x0F) as u32;
        let e1 = self.read_reg_async(reg::AEC_EXPOSURE_1).await? as u32;
        let e0 = self.read_reg_async(reg::AEC_EXPOSURE_0).await? as u32;
        let raw20 = (e2 << 16) | (e1 << 8) | e0;
        Ok((raw20 >> 4) as u16)
    }

    /// Async twin of [`Ov3660::read_exposure_us`].
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines_async().await?))
    }

    /// Async twin of [`Ov3660::set_exposure_lines`].
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let hw_max = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_LINES);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, hw_max);
        let raw20 = (clamped as u32) << 4;
        self.write_reg_async(reg::AEC_EXPOSURE_2, ((raw20 >> 16) & 0x0F) as u8)
            .await?;
        self.write_reg_async(reg::AEC_EXPOSURE_1, ((raw20 >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(reg::AEC_EXPOSURE_0, (raw20 & 0xFF) as u8)
            .await?;
        Ok(clamped)
    }

    /// Async twin of [`Ov3660::set_budget_capped_exposure_us`].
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

    /// Async twin of [`Ov3660::read_gain_q8`].
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::AEC_GAIN_H).await? & 0x03;
        let lo = self.read_reg_async(reg::AEC_GAIN_L).await?;
        Ok(code_to_gain_q8(u16::from_be_bytes([hi, lo])))
    }

    /// Async twin of [`Ov3660::read_flips`].
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        let tc20 = self.read_reg_async(reg::TIMING_TC_REG20).await?;
        let tc21 = self.read_reg_async(reg::TIMING_TC_REG21).await?;
        Ok((
            (tc21 & bits::TC21_HFLIP) == bits::TC21_HFLIP,
            (tc20 & bits::TC20_VFLIP) == bits::TC20_VFLIP,
        ))
    }

    /// Async twin of [`Ov3660::read_reg`].
    pub async fn read_reg_async(&mut self, addr: u16) -> Result<u8> {
        let reg_bytes = addr.to_be_bytes();
        let mut buf = [0u8; 1];
        self.i2c
            .write_read(self.addr, &reg_bytes, &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`Ov3660::write_reg`].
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov3660<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        if self.bus == OutputBus::Mipi1Lane {
            self.write_reg_async(reg::MIPI_CTRL00, bits::MIPI_ACTIVE)
                .await?;
        }
        self.write_reg_async(reg::FRAME_CTRL02, 0x00).await?;
        self.write_reg_async(reg::SYSTEM_CTROL0, bits::SYS_STREAM_ON)
            .await?;
        self.streaming = true;
        Ok(())
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SYSTEM_CTROL0, bits::SYS_STANDBY)
            .await?;
        if self.bus == OutputBus::Mipi1Lane {
            self.write_reg_async(reg::MIPI_CTRL00, bits::MIPI_STANDBY)
                .await?;
        }
        self.streaming = false;
        Ok(())
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        let lines = self.mode.info().exposure_us_to_lines(exposure_us, self.vts);
        let raw20 = (lines as u32) << 4;
        self.write_reg_async(reg::AEC_EXPOSURE_2, ((raw20 >> 16) & 0x0F) as u8)
            .await?;
        self.write_reg_async(reg::AEC_EXPOSURE_1, ((raw20 >> 8) & 0xFF) as u8)
            .await?;
        self.write_reg_async(reg::AEC_EXPOSURE_0, (raw20 & 0xFF) as u8)
            .await?;
        Ok(lines as u32)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_code(gain_q8);
        let [hi, lo] = code.to_be_bytes();
        self.write_reg_async(reg::AEC_GAIN_H, hi & 0x03).await?;
        self.write_reg_async(reg::AEC_GAIN_L, lo).await?;
        Ok(code)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let (vts, achieved) = self.compute_vts_for_fps(fps_x10)?;
        self.write_u16_be_async(reg::TIMING_VTS_H, vts).await?;
        self.vts = vts;
        Ok(achieved)
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.hflip = flip;
        self.write_reg_async(reg::TIMING_TC_REG21, self.tc21_value())
            .await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.vflip = flip;
        self.write_reg_async(reg::TIMING_TC_REG20, self.tc20_value())
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov3660<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov3660::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov3660::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov3660::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov3660<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Ov3660::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.info().vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.info().vts_limits();
        let applied = vts.clamp(min_vts, max_vts);
        self.write_u16_be_async(reg::TIMING_VTS_H, applied).await?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_capped_exposure_respects_guard_and_hw_margin() {
        for mode in [
            Mode::Qvga320x240,
            Mode::Vga640x480,
            Mode::Xga1024x768,
            Mode::Qxga2048x1536,
        ] {
            let info = mode.info();
            let frame_us = info.frame_period_us(info.vts_default);
            assert!(frame_us > 33_000);

            let max_us = info.max_exposure_us(info.vts_default, 500);
            assert!(max_us <= frame_us - 500);
            assert!(max_us >= frame_us - 600);

            let lines_no_guard = info.budget_capped_exposure_lines(info.vts_default, u32::MAX, 0);
            assert_eq!(lines_no_guard, info.vts_default - EXPOSURE_MARGIN);

            let lines_guarded =
                info.budget_capped_exposure_lines(info.vts_default, u32::MAX, 1_000);
            assert!(info.lines_to_exposure_us(lines_guarded) <= frame_us - 1_000);

            assert_eq!(
                info.budget_capped_exposure_lines(info.vts_default, 5_000, frame_us + 200),
                MIN_EXPOSURE_LINES
            );
            let small = info.budget_capped_exposure_lines(info.vts_default, 8_000, 500);
            assert_eq!(small, info.exposure_us_to_lines(8_000, info.vts_default));
        }
    }
}
