//! `#![no_std]` driver for the GalaxyCore GC2145 2-megapixel YUV422 / RGB565 CMOS image sensor.
//!
//! Register map, page-switching (`0xFE` pages 0..=3), window/crop/subsampling presets, exposure,
//! gain, flip/mirror, test-pattern, and DVP/MIPI streaming registers follow the GalaxyCore GC2145
//! datasheet and the open-source Linux mainline `drivers/media/i2c/gc2145.c` driver.
//!
//! Status: `untested on board` (verified with a stateful paged I2C register mock and RV32IMC LTO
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

/// Default 7-bit I2C slave address of the GC2145 (`0x3C`; 8-bit write `0x78`).
pub const DEFAULT_ADDR: u8 = 0x3C;

/// Expected chip ID high byte (`0xF0` = `0x21`).
pub const CHIP_ID_HIGH: u8 = 0x21;

/// Expected chip ID low byte (`0xF1` = `0x45`).
pub const CHIP_ID_LOW: u8 = 0x45;

/// Combined 16-bit expected chip identifier (`0x2145`).
pub const CHIP_ID: u16 = 0x2145;

/// Native full-resolution array width in pixels.
pub const FULL_WIDTH: u16 = 1600;

/// Native full-resolution array height in pixels.
pub const FULL_HEIGHT: u16 = 1200;

/// Minimum manual exposure in lines.
pub const MIN_EXPOSURE_LINES: u16 = 1;

/// Required margin between `VTS` and maximum exposure in whole lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Maximum 13-bit exposure register value (`0x1FFF`).
pub const MAX_EXPOSURE_REG: u16 = 0x1FFF;

/// Unity global gain code (`0x40` = 1.0x in Q6 format).
pub const GAIN_CODE_UNITY: u8 = 0x40;

/// Maximum global gain code (`0xFF` = ~3.98x in Q6 format).
pub const GAIN_CODE_MAX: u8 = 0xFF;

/// Post-software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Maximum 12-bit vertical blanking register value (`0x0FFF`).
const MAX_VB: u16 = 0x0FFF;

/// Minimum vertical blanking margin lines above active height.
const MIN_VB: u16 = 16;

/// Register bank page selected via register `0xFE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Page {
    /// Page 0: sensor timing, crop, subsampling, output format, manual exposure/gain, DVP pads.
    P0 = 0,
    /// Page 1: AEC/AWB tuning registers.
    P1 = 1,
    /// Page 2: ISP color/gamma/denoise registers.
    P2 = 2,
    /// Page 3: MIPI CSI-2 lane and stream control registers.
    P3 = 3,
}

/// GC2145 8-bit register addresses (grouped by page).
pub mod reg {
    /// Page select (`[1:0]`) and software reset (`bit 7 = 0x80`). Common across all pages.
    pub const PAGE_SELECT: u8 = 0xFE;
    /// Chip ID high byte (`0x21`, Page 0).
    pub const CHIP_ID_H: u8 = 0xF0;
    /// Chip ID low byte (`0x45`, Page 0).
    pub const CHIP_ID_L: u8 = 0xF1;
    /// DVP output pad enable (`0x0F` = active, `0x00` = standby, Page 0).
    pub const SYNC_PAD_IO_EN: u8 = 0xF2;
    /// Clock divider mode (`0x00` = UXGA, `0x11` = 2x2 subsampled, Page 0).
    pub const CLK_DIV_MODE: u8 = 0xFA;
    /// Scaler mode (`0x00` = bypass, `0x01` = 2x2 scaler, Page 0).
    pub const SCALER_MODE: u8 = 0xFD;

    /// Manual exposure high byte (`[4:0]`, Page 0).
    pub const EXPOSURE_H: u8 = 0x03;
    /// Manual exposure low byte (`[7:0]`, Page 0).
    pub const EXPOSURE_L: u8 = 0x04;
    /// Horizontal blanking high byte (Page 0).
    pub const HB_H: u8 = 0x05;
    /// Horizontal blanking low byte (Page 0).
    pub const HB_L: u8 = 0x06;
    /// Vertical blanking high byte (Page 0).
    pub const VB_H: u8 = 0x07;
    /// Vertical blanking low byte (Page 0).
    pub const VB_L: u8 = 0x08;
    /// Array row start high byte (Page 0).
    pub const ROW_START_H: u8 = 0x09;
    /// Array row start low byte (Page 0).
    pub const ROW_START_L: u8 = 0x0A;
    /// Array column start high byte (Page 0).
    pub const COL_START_H: u8 = 0x0B;
    /// Array column start low byte (Page 0).
    pub const COL_START_L: u8 = 0x0C;
    /// Capture window height high byte (Page 0).
    pub const WIN_HEIGHT_H: u8 = 0x0D;
    /// Capture window height low byte (Page 0).
    pub const WIN_HEIGHT_L: u8 = 0x0E;
    /// Capture window width high byte (Page 0).
    pub const WIN_WIDTH_H: u8 = 0x0F;
    /// Capture window width low byte (Page 0).
    pub const WIN_WIDTH_L: u8 = 0x10;
    /// CISCTL mode 1 (`bit 0` = HFLIP, `bit 1` = VFLIP, base `0x14`, Page 0).
    pub const CISCTL_MODE1: u8 = 0x17;
    /// CISCTL mode 2 (Page 0).
    pub const CISCTL_MODE2: u8 = 0x18;
    /// ISP block enable 0 (Page 0).
    pub const ISP_EN0: u8 = 0x80;
    /// Output pixel format selector (`0x00` UYVY, `0x02` YUYV, `0x06` RGB565, Page 0).
    pub const OUTPUT_FORMAT: u8 = 0x83;
    /// Debug mode 2 (`bit 0` = color bar test pattern, Page 0).
    pub const DEBUG_MODE2: u8 = 0x8C;
    /// Output crop enable (`bit 0`, Page 0).
    pub const CROP_EN: u8 = 0x90;
    /// Crop Y offset high byte (Page 0).
    pub const CROP_Y_H: u8 = 0x91;
    /// Crop Y offset low byte (Page 0).
    pub const CROP_Y_L: u8 = 0x92;
    /// Crop X offset high byte (Page 0).
    pub const CROP_X_H: u8 = 0x93;
    /// Crop X offset low byte (Page 0).
    pub const CROP_X_L: u8 = 0x94;
    /// Crop output height high byte (Page 0).
    pub const CROP_H_H: u8 = 0x95;
    /// Crop output height low byte (Page 0).
    pub const CROP_H_L: u8 = 0x96;
    /// Crop output width high byte (Page 0).
    pub const CROP_W_H: u8 = 0x97;
    /// Crop output width low byte (Page 0).
    pub const CROP_W_L: u8 = 0x98;
    /// Subsampling ratio (`[7:4]` row, `[3:0]` col, Page 0).
    pub const SUBSAMPLE: u8 = 0x99;
    /// Global analog/digital gain (`0x40` = 1.0x, Page 0).
    pub const GLOBAL_GAIN: u8 = 0xB0;
    /// Auto pre-gain (`0x40` = 1.0x, Page 0).
    pub const AUTO_PREGAIN: u8 = 0xB1;
    /// Auto exposure control enable (`0x00` = manual, `0x01` = AEC on, Page 0).
    pub const AEC_EN: u8 = 0xB6;

    /// MIPI CSI-2 stream control (Page 3: `0x94` = 2-lane on, `0x00` = LP-11 standby).
    pub const P3_MIPI_CTRL: u8 = 0x10;
}

/// GC2145 control register bit masks.
pub mod bits {
    /// `PAGE_SELECT`: Software reset command (`0x80`).
    pub const SOFT_RESET: u8 = 0x80;
    /// `CISCTL_MODE1`: Base value with normal orientation.
    pub const CISCTL_MODE1_BASE: u8 = 0x14;
    /// `CISCTL_MODE1`: Horizontal mirror bit.
    pub const CISCTL_HFLIP: u8 = 0x01;
    /// `CISCTL_MODE1`: Vertical flip bit.
    pub const CISCTL_VFLIP: u8 = 0x02;
    /// `DEBUG_MODE2`: Color bar test pattern enable.
    pub const DEBUG_COLORBAR: u8 = 0x01;
    /// `CROP_EN`: Output crop window enable.
    pub const CROP_ENABLE: u8 = 0x01;
    /// `AEC_EN`: Auto-exposure enable bit.
    pub const AEC_ENABLE: u8 = 0x01;
    /// `SYNC_PAD_IO_EN`: Enable DVP pixel clock, HSYNC, VSYNC, and data pads.
    pub const DVP_PADS_ON: u8 = 0x0F;
    /// `SYNC_PAD_IO_EN`: Tri-state / standby DVP pads.
    pub const DVP_PADS_OFF: u8 = 0x00;
    /// Page 3 `P3_MIPI_CTRL`: Enable 2-lane MIPI CSI-2 output.
    pub const MIPI_2LANE_ON: u8 = 0x94;
    /// Page 3 `P3_MIPI_CTRL`: MIPI LP-11 standby.
    pub const MIPI_OFF: u8 = 0x00;
}

/// Output pixel bus interface used by the GC2145.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputBus {
    /// 8-bit parallel DVP interface (`SYNC_PAD_IO_EN`).
    Dvp,
    /// 2-lane MIPI CSI-2 interface (`Page 3, P3_MIPI_CTRL`).
    Mipi2Lane,
}

/// Output pixel format programmed into `OUTPUT_FORMAT` (`Page 0, 0x83`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    /// 16-bit YUV 4:2:2 `CbYCrY` (`UYVY`, `0x00`).
    Uyvy,
    /// 16-bit YUV 4:2:2 `YCbYCr` (`YUYV`, `0x02`).
    Yuyv,
    /// 16-bit `RGB565` (`0x06`).
    Rgb565,
}

impl PixelFormat {
    /// Returns the `OUTPUT_FORMAT` register value for this format.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Uyvy => 0x00,
            Self::Yuyv => 0x02,
            Self::Rgb565 => 0x06,
        }
    }
}

/// Resolution presets supported by the GC2145 driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mode {
    /// `320 x 240` QVGA (4x4 subsampled + cropped, nominal 30 fps).
    Qvga320x240,
    /// `640 x 480` VGA (2x2 subsampled + cropped, nominal 30 fps).
    Vga640x480,
    /// `800 x 600` SVGA (2x2 subsampled, nominal 30 fps).
    Svga800x600,
    /// `1600 x 1200` UXGA (full 2MP frame, nominal 15 fps).
    Uxga1600x1200,
}

/// Fixed timing and window parameters for a [`Mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Output active width in pixels.
    pub width: u16,
    /// Output active height in lines.
    pub height: u16,
    /// Sensor capture window width before crop/subsampling.
    pub win_width: u16,
    /// Sensor capture window height before crop/subsampling.
    pub win_height: u16,
    /// Horizontal blanking register value (`HB`).
    pub hb: u16,
    /// Default vertical blanking register value (`VB`).
    pub vb_default: u16,
    /// Default total vertical lines (`VTS = active_rows + vb + 16`).
    pub vts_default: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`300` = `30.0 fps`).
    pub nominal_fps_x10: u32,
    /// `SUBSAMPLE` (`0x99`) register byte.
    pub subsample: u8,
    /// `CLK_DIV_MODE` (`0xFA`) register byte.
    pub clk_div: u8,
    /// `SCALER_MODE` (`0xFD`) register byte.
    pub scaler_mode: u8,
    /// Output crop X offset.
    pub crop_x: u16,
    /// Output crop Y offset.
    pub crop_y: u16,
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
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and the
    /// 13-bit `MAX_EXPOSURE_REG` ceiling.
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
    let svga = Mode::Svga800x600.info();
    let uxga = Mode::Uxga1600x1200.info();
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
    assert!(svga.frame_period_us(svga.vts_default) > 33_000);
    assert!(
        svga.max_exposure_us(svga.vts_default, 500) <= svga.frame_period_us(svga.vts_default) - 500
    );
    assert!(uxga.frame_period_us(uxga.vts_default) > 66_000);
    assert!(
        uxga.max_exposure_us(uxga.vts_default, 500) <= uxga.frame_period_us(uxga.vts_default) - 500
    );
    assert!(
        uxga.budget_capped_exposure_lines(uxga.vts_default, u32::MAX, 0)
            <= uxga.vts_default - EXPOSURE_MARGIN
    );
};

impl Mode {
    /// Returns static window and timing descriptors for `self`.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                win_width: 1616,
                win_height: 1216,
                hb: 0x0190,
                vb_default: 0x0040,
                vts_default: 680,
                line_time_100ns: 490, // 680 * 49.0 us = 33.32 ms (~30.0 fps)
                nominal_fps_x10: 300,
                subsample: 0x44,
                clk_div: 0x11,
                scaler_mode: 0x01,
                crop_x: 40,
                crop_y: 30,
            },
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                win_width: 1616,
                win_height: 1216,
                hb: 0x0190,
                vb_default: 0x0040,
                vts_default: 680,
                line_time_100ns: 490,
                nominal_fps_x10: 300,
                subsample: 0x22,
                clk_div: 0x11,
                scaler_mode: 0x01,
                crop_x: 80,
                crop_y: 60,
            },
            Self::Svga800x600 => ModeInfo {
                width: 800,
                height: 600,
                win_width: 1616,
                win_height: 1216,
                hb: 0x0190,
                vb_default: 0x0040,
                vts_default: 680,
                line_time_100ns: 490,
                nominal_fps_x10: 300,
                subsample: 0x22,
                clk_div: 0x11,
                scaler_mode: 0x01,
                crop_x: 0,
                crop_y: 0,
            },
            Self::Uxga1600x1200 => ModeInfo {
                width: 1600,
                height: 1200,
                win_width: 1616,
                win_height: 1216,
                hb: 0x01E0,
                vb_default: 0x0020,
                vts_default: 1248,
                line_time_100ns: 534, // 1248 * 53.4 us = 66.64 ms (~15.0 fps)
                nominal_fps_x10: 150,
                subsample: 0x11,
                clk_div: 0x00,
                scaler_mode: 0x00,
                crop_x: 0,
                crop_y: 0,
            },
        }
    }
}

/// Converts a Q8.8 fixed-point gain multiplier (`256` = `1.0x`) to the GC2145 Q6 global gain code.
pub const fn gain_q8_to_code(gain_q8: u16) -> u8 {
    let scaled = gain_q8 >> 2;
    if scaled < GAIN_CODE_UNITY as u16 {
        GAIN_CODE_UNITY
    } else if scaled > GAIN_CODE_MAX as u16 {
        GAIN_CODE_MAX
    } else {
        scaled as u8
    }
}

/// Converts a GC2145 Q6 global gain code (`0x40` = `1.0x`) back to a Q8.8 gain multiplier.
pub const fn code_to_gain_q8(code: u8) -> u16 {
    (code as u16) << 2
}

/// Configuration parameters for [`Gc2145::init`] / [`Gc2145::init_async`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// Resolution preset (`QVGA`, `VGA`, `SVGA`, or `UXGA`).
    pub mode: Mode,
    /// Output pixel format (`UYVY`, `YUYV`, or `RGB565`).
    pub format: PixelFormat,
    /// Pixel output bus (`Dvp` or `Mipi2Lane`).
    pub bus: OutputBus,
    /// Enable horizontal mirror.
    pub hflip: bool,
    /// Enable vertical flip.
    pub vflip: bool,
    /// Enable internal color bar test pattern.
    pub colorbar: bool,
}

impl SensorConfig {
    /// Default configuration: `VGA 640x480`, `RGB565`, DVP bus, normal orientation, no test pattern.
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

/// GalaxyCore GC2145 2MP CMOS camera sensor driver.
#[derive(Debug)]
pub struct Gc2145<I> {
    i2c: I,
    addr: u8,
    configured: bool,
    current_page: Option<Page>,
    mode: Mode,
    format: PixelFormat,
    bus: OutputBus,
    vts: u16,
    hflip: bool,
    vflip: bool,
    streaming: bool,
}

impl<I> Gc2145<I> {
    /// Wraps an I2C bus using the default GC2145 address (`0x3C`) without bus I/O.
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
            bus: OutputBus::Dvp,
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

    /// Returns the configured pixel output bus.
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

    fn cisctl_mode1_value(&self) -> u8 {
        let mut val = bits::CISCTL_MODE1_BASE;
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

impl<I> SensorTimingInfo for Gc2145<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let info = self.mode.info();
        // Exact integer PLL ratios at 24 MHz XCLK matching each mode's line_time_100ns:
        // QVGA/VGA/SVGA: 24 MHz * 10 / (2 * 4) = 30 MHz, HTS = 1470 -> 49.0 us/line.
        // UXGA:          24 MHz * 10 / (2 * 3) = 40 MHz, HTS = 2136 -> 53.4 us/line.
        let (pll_mult, pll_prediv, pll_sysdiv, hts) = match self.mode {
            Mode::Qvga320x240 | Mode::Vga640x480 | Mode::Svga800x600 => (10, 2, 4, 1_470),
            Mode::Uxga1600x1200 => (10, 2, 3, 2_136),
        };
        let lanes = match self.bus {
            OutputBus::Mipi2Lane => 2,
            OutputBus::Dvp => 1,
        };
        SensorClockProfile {
            xclk_hz: 24_000_000,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts,
            vts: self.vts,
            active_height: info.height,
            bpp: 16,
            lanes,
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

impl<I: I2c> Gc2145<I> {
    /// Selects a register bank page (`0..=3`) via `0xFE` if not already active.
    pub fn select_page(&mut self, page: Page) -> Result<()> {
        if self.current_page == Some(page) {
            return Ok(());
        }
        self.write_raw(reg::PAGE_SELECT, page as u8)?;
        self.current_page = Some(page);
        Ok(())
    }

    /// Reads the 16-bit GC2145 chip identifier (`0xF0:0xF1`).
    pub fn read_chip_id(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        let hi = self.read_raw(reg::CHIP_ID_H)?;
        let lo = self.read_raw(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes the sensor and verifies `0xF0 == 0x21` and `0xF1 == 0x45`.
    pub fn probe(&mut self) -> Result<u16> {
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

    /// Probes, soft-resets, configures mode, pixel format, orientation, and test pattern.
    ///
    /// Leaves the sensor in standby; call [`CameraControl::stream_on`] to begin output.
    pub fn init<D: DelayNs>(&mut self, config: &SensorConfig, delay: &mut D) -> Result<u16> {
        let id = self.probe()?;
        self.soft_reset(delay)?;

        self.bus = config.bus;
        self.hflip = config.hflip;
        self.vflip = config.vflip;

        self.configure_mode(config.mode, config.format)?;
        self.set_manual_exposure_mode()?;
        self.set_colorbar(config.colorbar)?;
        self.stream_off()?;
        Ok(id)
    }

    /// Programs window, blanking, subsampling, crop, and pixel format registers for `(mode, format)`.
    pub fn configure_mode(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.select_page(Page::P0)?;

        self.write_u16_be(reg::HB_H, reg::HB_L, info.hb)?;
        self.write_u16_be(reg::VB_H, reg::VB_L, info.vb_default)?;
        self.write_u16_be(reg::ROW_START_H, reg::ROW_START_L, 0)?;
        self.write_u16_be(reg::COL_START_H, reg::COL_START_L, 0)?;
        self.write_u16_be(reg::WIN_HEIGHT_H, reg::WIN_HEIGHT_L, info.win_height)?;
        self.write_u16_be(reg::WIN_WIDTH_H, reg::WIN_WIDTH_L, info.win_width)?;

        self.write_raw(reg::CISCTL_MODE1, self.cisctl_mode1_value())?;
        self.write_raw(reg::CISCTL_MODE2, 0x02)?;
        self.write_raw(reg::CLK_DIV_MODE, info.clk_div)?;
        self.write_raw(reg::SCALER_MODE, info.scaler_mode)?;
        self.write_raw(reg::SUBSAMPLE, info.subsample)?;

        self.write_raw(reg::CROP_EN, bits::CROP_ENABLE)?;
        self.write_u16_be(reg::CROP_Y_H, reg::CROP_Y_L, info.crop_y)?;
        self.write_u16_be(reg::CROP_X_H, reg::CROP_X_L, info.crop_x)?;
        self.write_u16_be(reg::CROP_H_H, reg::CROP_H_L, info.height)?;
        self.write_u16_be(reg::CROP_W_H, reg::CROP_W_L, info.width)?;

        self.write_raw(reg::OUTPUT_FORMAT, format.reg_value())?;

        self.configured = true;
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;
        Ok(())
    }

    /// Disables internal auto-exposure so manual exposure and gain writes take effect immediately.
    pub fn set_manual_exposure_mode(&mut self) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(reg::AEC_EN, 0x00)?;
        self.write_raw(reg::AUTO_PREGAIN, GAIN_CODE_UNITY)
    }

    /// Enables or disables the internal color bar test pattern (`DEBUG_MODE2.bit0`).
    pub fn set_colorbar(&mut self, enable: bool) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(
            reg::DEBUG_MODE2,
            if enable { bits::DEBUG_COLORBAR } else { 0 },
        )
    }

    /// Reads the live 13-bit manual exposure line count (`EXPOSURE_H:EXPOSURE_L`).
    pub fn read_exposure_lines(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        let hi = self.read_raw(reg::EXPOSURE_H)? & 0x1F;
        let lo = self.read_raw(reg::EXPOSURE_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Reads the live manual exposure converted to microseconds for the active mode.
    pub fn read_exposure_us(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines()?))
    }

    /// Writes manual exposure in whole lines, clamped to `[MIN_EXPOSURE_LINES, min(vts - 4, MAX_EXPOSURE_REG)]`.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let hw_max = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_REG);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, hw_max);
        let [hi, lo] = (clamped & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page(Page::P0)?;
        self.write_raw(reg::EXPOSURE_H, hi)?;
        self.write_raw(reg::EXPOSURE_L, lo)?;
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

    /// Reads the live global gain register (`GLOBAL_GAIN`) converted to Q8.8 multiplier.
    pub fn read_gain_q8(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        Ok(code_to_gain_q8(self.read_raw(reg::GLOBAL_GAIN)?))
    }

    /// Reads the live `(hflip, vflip)` flags from `CISCTL_MODE1`.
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

impl<I: I2c> CameraControl for Gc2145<I> {
    fn stream_on(&mut self) -> Result<()> {
        match self.bus {
            OutputBus::Dvp => {
                self.select_page(Page::P0)?;
                self.write_raw(reg::SYNC_PAD_IO_EN, bits::DVP_PADS_ON)?;
            }
            OutputBus::Mipi2Lane => {
                self.select_page(Page::P3)?;
                self.write_raw(reg::P3_MIPI_CTRL, bits::MIPI_2LANE_ON)?;
            }
        }
        self.streaming = true;
        Ok(())
    }

    fn stream_off(&mut self) -> Result<()> {
        match self.bus {
            OutputBus::Dvp => {
                self.select_page(Page::P0)?;
                self.write_raw(reg::SYNC_PAD_IO_EN, bits::DVP_PADS_OFF)?;
            }
            OutputBus::Mipi2Lane => {
                self.select_page(Page::P3)?;
                self.write_raw(reg::P3_MIPI_CTRL, bits::MIPI_OFF)?;
            }
        }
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
        self.select_page(Page::P0)?;
        self.write_u16_be(reg::VB_H, reg::VB_L, vb)?;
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

impl<I: I2c> BudgetCappedExposure for Gc2145<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc2145::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc2145::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc2145::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Gc2145<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Gc2145::frame_period_us(self)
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
        self.write_u16_be(reg::VB_H, reg::VB_L, vb)?;
        self.vts = applied;
        Ok(applied)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Gc2145<I> {
    /// Async twin of [`Gc2145::select_page`].
    pub async fn select_page_async(&mut self, page: Page) -> Result<()> {
        if self.current_page == Some(page) {
            return Ok(());
        }
        self.write_raw_async(reg::PAGE_SELECT, page as u8).await?;
        self.current_page = Some(page);
        Ok(())
    }

    /// Async twin of [`Gc2145::read_chip_id`].
    pub async fn read_chip_id_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        let hi = self.read_raw_async(reg::CHIP_ID_H).await?;
        let lo = self.read_raw_async(reg::CHIP_ID_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Gc2145::probe`].
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.read_chip_id_async().await?;
        if id != CHIP_ID {
            return Err(Status::NOT_FOUND);
        }
        Ok(id)
    }

    /// Async twin of [`Gc2145::soft_reset`].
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

    /// Async twin of [`Gc2145::init`].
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

        self.configure_mode_async(config.mode, config.format)
            .await?;
        self.set_manual_exposure_mode_async().await?;
        self.set_colorbar_async(config.colorbar).await?;
        self.stream_off_async().await?;
        Ok(id)
    }

    /// Async twin of [`Gc2145::configure_mode`].
    pub async fn configure_mode_async(&mut self, mode: Mode, format: PixelFormat) -> Result<()> {
        let info = mode.info();
        self.select_page_async(Page::P0).await?;

        self.write_u16_be_async(reg::HB_H, reg::HB_L, info.hb)
            .await?;
        self.write_u16_be_async(reg::VB_H, reg::VB_L, info.vb_default)
            .await?;
        self.write_u16_be_async(reg::ROW_START_H, reg::ROW_START_L, 0)
            .await?;
        self.write_u16_be_async(reg::COL_START_H, reg::COL_START_L, 0)
            .await?;
        self.write_u16_be_async(reg::WIN_HEIGHT_H, reg::WIN_HEIGHT_L, info.win_height)
            .await?;
        self.write_u16_be_async(reg::WIN_WIDTH_H, reg::WIN_WIDTH_L, info.win_width)
            .await?;

        self.write_raw_async(reg::CISCTL_MODE1, self.cisctl_mode1_value())
            .await?;
        self.write_raw_async(reg::CISCTL_MODE2, 0x02).await?;
        self.write_raw_async(reg::CLK_DIV_MODE, info.clk_div)
            .await?;
        self.write_raw_async(reg::SCALER_MODE, info.scaler_mode)
            .await?;
        self.write_raw_async(reg::SUBSAMPLE, info.subsample).await?;

        self.write_raw_async(reg::CROP_EN, bits::CROP_ENABLE)
            .await?;
        self.write_u16_be_async(reg::CROP_Y_H, reg::CROP_Y_L, info.crop_y)
            .await?;
        self.write_u16_be_async(reg::CROP_X_H, reg::CROP_X_L, info.crop_x)
            .await?;
        self.write_u16_be_async(reg::CROP_H_H, reg::CROP_H_L, info.height)
            .await?;
        self.write_u16_be_async(reg::CROP_W_H, reg::CROP_W_L, info.width)
            .await?;

        self.write_raw_async(reg::OUTPUT_FORMAT, format.reg_value())
            .await?;

        self.configured = true;
        self.mode = mode;
        self.format = format;
        self.vts = info.vts_default;
        Ok(())
    }

    /// Async twin of [`Gc2145::set_manual_exposure_mode`].
    pub async fn set_manual_exposure_mode_async(&mut self) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::AEC_EN, 0x00).await?;
        self.write_raw_async(reg::AUTO_PREGAIN, GAIN_CODE_UNITY)
            .await
    }

    /// Async twin of [`Gc2145::set_colorbar`].
    pub async fn set_colorbar_async(&mut self, enable: bool) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(
            reg::DEBUG_MODE2,
            if enable { bits::DEBUG_COLORBAR } else { 0 },
        )
        .await
    }

    /// Async twin of [`Gc2145::read_exposure_lines`].
    pub async fn read_exposure_lines_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        let hi = self.read_raw_async(reg::EXPOSURE_H).await? & 0x1F;
        let lo = self.read_raw_async(reg::EXPOSURE_L).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`Gc2145::read_exposure_us`].
    pub async fn read_exposure_us_async(&mut self) -> Result<u32> {
        Ok(self
            .mode
            .info()
            .lines_to_exposure_us(self.read_exposure_lines_async().await?))
    }

    /// Async twin of [`Gc2145::set_exposure_lines`].
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let hw_max = self
            .vts
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(MIN_EXPOSURE_LINES, MAX_EXPOSURE_REG);
        let clamped = lines.clamp(MIN_EXPOSURE_LINES, hw_max);
        let [hi, lo] = (clamped & MAX_EXPOSURE_REG).to_be_bytes();
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(reg::EXPOSURE_H, hi).await?;
        self.write_raw_async(reg::EXPOSURE_L, lo).await?;
        Ok(clamped)
    }

    /// Async twin of [`Gc2145::set_budget_capped_exposure_us`].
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

    /// Async twin of [`Gc2145::read_gain_q8`].
    pub async fn read_gain_q8_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        Ok(code_to_gain_q8(
            self.read_raw_async(reg::GLOBAL_GAIN).await?,
        ))
    }

    /// Async twin of [`Gc2145::read_flips`].
    pub async fn read_flips_async(&mut self) -> Result<(bool, bool)> {
        self.select_page_async(Page::P0).await?;
        let val = self.read_raw_async(reg::CISCTL_MODE1).await?;
        Ok((
            (val & bits::CISCTL_HFLIP) != 0,
            (val & bits::CISCTL_VFLIP) != 0,
        ))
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Gc2145<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        match self.bus {
            OutputBus::Dvp => {
                self.select_page_async(Page::P0).await?;
                self.write_raw_async(reg::SYNC_PAD_IO_EN, bits::DVP_PADS_ON)
                    .await?;
            }
            OutputBus::Mipi2Lane => {
                self.select_page_async(Page::P3).await?;
                self.write_raw_async(reg::P3_MIPI_CTRL, bits::MIPI_2LANE_ON)
                    .await?;
            }
        }
        self.streaming = true;
        Ok(())
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        match self.bus {
            OutputBus::Dvp => {
                self.select_page_async(Page::P0).await?;
                self.write_raw_async(reg::SYNC_PAD_IO_EN, bits::DVP_PADS_OFF)
                    .await?;
            }
            OutputBus::Mipi2Lane => {
                self.select_page_async(Page::P3).await?;
                self.write_raw_async(reg::P3_MIPI_CTRL, bits::MIPI_OFF)
                    .await?;
            }
        }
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
        self.select_page_async(Page::P0).await?;
        self.write_u16_be_async(reg::VB_H, reg::VB_L, vb).await?;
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Gc2145<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc2145::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc2145::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc2145::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Gc2145<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.info().vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Gc2145::frame_period_us(self)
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
        self.write_u16_be_async(reg::VB_H, reg::VB_L, vb).await?;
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
            Mode::Svga800x600,
            Mode::Uxga1600x1200,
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
