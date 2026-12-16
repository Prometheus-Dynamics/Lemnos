//! Generic, board-agnostic GalaxyCore GC032A VGA (`640x480`) DVP / SPI CMOS image sensor
//! driver over I2C (`0x21`, 8-bit register addresses with `0xFE` bank page selection).
//!
//! Status: `untested on board`.
//!
//! Supports `VGA 640x480`, `QVGA 320x240`, and `QQVGA 160x120` resolution presets across `UYVY`,
//! `YUYV`, and `RGB565` pixel formats, DVP parallel vs SPI serial output interface selection,
//! software standby/stream, 12-bit manual exposure (`0x03`/`0x04`), linear Q6 analog gain
//! (`0xB0`, `0x40..=0xFF` = `1.0x..=3.98x`), vertical-blanking frame-rate control, horizontal
//! mirror / vertical flip (`0x17`), color-bar test pattern (`0x4C`), and caller-supplied paged
//! initialization tables via [`Gc032a::init_with_table`]. All exposure, VTS, frame-rate, and gain
//! math uses pure 32-bit integer arithmetic with zero floating-point codegen, zero `__udivdi3`,
//! and zero steady-state heap allocations. Implements [`CameraControl`] and [`AsyncCameraControl`].
//!
//! Register addresses, 7-bit I2C address (`0x21`), chip ID (`0xF0 = 0x23`, `0xF1 = 0x2A`),
//! page select / soft reset (`0xFE`), 12-bit exposure (`0x03`/`0x04`), blanking (`0x05..=0x08`),
//! flips (`0x17`), output format (`0x44`), debug colorbar (`0x4C`), subsampling (`0x54`),
//! global gain (`0xB0`), AEC toggle (`0xB6`), and output pad / SPI control (`0xF2`, Page 3 `0x01`)
//! are transcribed from the GalaxyCore GC032A Datasheet and open-source MCU GC032A drivers.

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

/// Default 7-bit I2C slave address of the GC032A (`0x21`; 8-bit `0x42`/`0x43`).
pub const DEFAULT_ADDRESS: u8 = 0x21;

/// Expected 16-bit chip ID (`0xF0 = 0x23`, `0xF1 = 0x2A`).
pub const CHIP_ID: u16 = 0x232A;

/// Native VGA width in pixels (`640`).
pub const ARRAY_WIDTH: u16 = 640;
/// Native VGA height in lines (`480`).
pub const ARRAY_HEIGHT: u16 = 480;

/// Nominal 30 FPS internal pixel clock rate in Hz (`12 MHz` = `24 MHz MCLK / 2`).
pub const PIXEL_RATE_12MHZ_HZ: u32 = 12_000_000;
/// High-rate internal pixel clock in Hz (`24 MHz`).
pub const PIXEL_RATE_24MHZ_HZ: u32 = 24_000_000;

/// Default horizontal blanking (`160` -> `HTS = 640 + 160 = 800`).
pub const DEFAULT_HBLANK: u16 = 160;
/// Default vertical blanking (`20` -> `VTS = 480 + 20 = 500`, exact `30.0 FPS` at `12 MHz`).
pub const DEFAULT_VBLANK: u16 = 20;
/// Minimum vertical blanking in lines (`16`).
pub const MIN_VBLANK: u16 = 16;
/// Maximum 12-bit vertical blanking (`0x0FFF`).
pub const MAX_VBLANK: u16 = 0x0FFF;

/// Minimum manual exposure in whole lines (`1`).
pub const EXPOSURE_MIN: u16 = 1;
/// Maximum 12-bit manual exposure register value (`0x0FFF`).
pub const EXPOSURE_MAX: u16 = 0x0FFF;
/// Required margin between `VTS` and maximum exposure (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;

/// Unity global analog gain code (`0x40` = `1.0x` in Q6 format).
pub const GAIN_MIN: u8 = 0x40;
/// Maximum global analog gain code (`0xFF` = `255/64` = `3.984x`).
pub const GAIN_MAX: u8 = 0xFF;

/// Software-reset settle delay in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Register bank page selected via register `0xFE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Page {
    /// Page 0: timing, window, subsampling, output format, exposure, gain, DVP pads, chip ID.
    #[default]
    P0 = 0x00,
    /// Page 1: ISP / AEC / AWB tuning registers.
    P1 = 0x01,
    /// Page 2: gamma / color matrix registers.
    P2 = 0x02,
    /// Page 3: SPI serial interface configuration registers.
    P3 = 0x03,
}

/// GalaxyCore GC032A 8-bit register addresses (Page 0 unless noted).
pub mod reg {
    /// Manual 12-bit exposure high byte (`[3:0]`).
    pub const EXPOSURE_H: u8 = 0x03;
    /// Manual 12-bit exposure low byte (`[7:0]`).
    pub const EXPOSURE_L: u8 = 0x04;
    /// Horizontal blanking high byte (`[3:0]`).
    pub const HB_H: u8 = 0x05;
    /// Horizontal blanking low byte.
    pub const HB_L: u8 = 0x06;
    /// Vertical blanking high byte (`[3:0]`).
    pub const VB_H: u8 = 0x07;
    /// Vertical blanking low byte.
    pub const VB_L: u8 = 0x08;
    /// Window row start high byte.
    pub const ROW_START_H: u8 = 0x09;
    /// Window row start low byte.
    pub const ROW_START_L: u8 = 0x0A;
    /// Window column start high byte.
    pub const COL_START_H: u8 = 0x0B;
    /// Window column start low byte.
    pub const COL_START_L: u8 = 0x0C;
    /// Window height high byte.
    pub const WIN_HEIGHT_H: u8 = 0x0D;
    /// Window height low byte.
    pub const WIN_HEIGHT_L: u8 = 0x0E;
    /// Window width high byte.
    pub const WIN_WIDTH_H: u8 = 0x0F;
    /// Window width low byte.
    pub const WIN_WIDTH_L: u8 = 0x10;
    /// CISCTL mode 1 (`bit 0` HFLIP, `bit 1` VFLIP, base `0x14`).
    pub const CISCTL_MODE1: u8 = 0x17;
    /// Output pixel format (`0x00` UYVY, `0x02` YUYV, `0x06` RGB565).
    pub const OUTPUT_FORMAT: u8 = 0x44;
    /// Debug mode (`bit 0` = color bar test pattern).
    pub const DEBUG_MODE: u8 = 0x4C;
    /// Subsampling ratio (`0x00` 1:1 VGA, `0x22` 2:2 QVGA, `0x44` 4:4 QQVGA).
    pub const SUBSAMPLE_MODE: u8 = 0x54;
    /// Global analog gain (`0x40..=0xFF`, `0x40` = `1.0x`).
    pub const GLOBAL_GAIN: u8 = 0xB0;
    /// AEC enable (`0x00` manual, `0x01` AEC enabled).
    pub const AEC_EN: u8 = 0xB6;
    /// Chip ID high byte (`0x23`, Page 0).
    pub const CHIP_ID_H: u8 = 0xF0;
    /// Chip ID low byte (`0x2A`, Page 0).
    pub const CHIP_ID_L: u8 = 0xF1;
    /// Output pad enable (`0x0F` DVP active, `0x03` SPI active, `0x00` standby).
    pub const PAD_OUTPUT_EN: u8 = 0xF2;
    /// Page select (`[1:0]`) and software reset (`bit 7 = 0x80`). Common across all pages.
    pub const PAGE_SELECT: u8 = 0xFE;

    /// Page 3: SPI interface control (`0x01` enable 1-wire SPI output, `0x00` disable).
    pub const P3_SPI_CTRL: u8 = 0x01;

    /// `PAGE_SELECT` software reset bit (`0x80`).
    pub const SOFT_RESET: u8 = 0x80;
    /// `CISCTL_MODE1` base value (`0x14`).
    pub const CISCTL_BASE: u8 = 0x14;
    /// `CISCTL_MODE1` horizontal mirror (`bit 0`).
    pub const CISCTL_HFLIP: u8 = 1 << 0;
    /// `CISCTL_MODE1` vertical flip (`bit 1`).
    pub const CISCTL_VFLIP: u8 = 1 << 1;
    /// `PAD_OUTPUT_EN` DVP parallel pads active (`0x0F`).
    pub const PAD_DVP_ON: u8 = 0x0F;
    /// `PAD_OUTPUT_EN` SPI serial pads active (`0x03`).
    pub const PAD_SPI_ON: u8 = 0x03;
    /// `PAD_OUTPUT_EN` pads tri-stated / standby (`0x00`).
    pub const PAD_STANDBY: u8 = 0x00;
    /// `DEBUG_MODE` color bar enable (`bit 0`).
    pub const DEBUG_COLORBAR: u8 = 1 << 0;
}

/// One paged 8-bit register / 8-bit value entry for initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// Register bank page (`0xFE`).
    pub page: Page,
    /// 8-bit register address within `page`.
    pub reg: u8,
    /// 8-bit register value.
    pub val: u8,
}

impl RegVal {
    /// Creates a Page 0 register-value entry.
    pub const fn p0(reg: u8, val: u8) -> Self {
        Self {
            page: Page::P0,
            reg,
            val,
        }
    }

    /// Creates a register-value entry on an explicit `page`.
    pub const fn new(page: Page, reg: u8, val: u8) -> Self {
        Self { page, reg, val }
    }
}

/// Pixel data transport interface (`DVP` parallel vs `SPI` serial).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InterfaceMode {
    /// 8-bit parallel DVP (`PAD_OUTPUT_EN = 0x0F`, Page 3 `SPI_CTRL = 0x00`).
    #[default]
    Dvp,
    /// Serial SPI camera interface (`PAD_OUTPUT_EN = 0x03`, Page 3 `SPI_CTRL = 0x01`).
    Spi,
}

impl InterfaceMode {
    const fn pad_on_byte(self) -> u8 {
        match self {
            Self::Dvp => reg::PAD_DVP_ON,
            Self::Spi => reg::PAD_SPI_ON,
        }
    }

    const fn p3_spi_ctrl(self) -> u8 {
        match self {
            Self::Dvp => 0x00,
            Self::Spi => 0x01,
        }
    }
}

/// Output pixel format (`reg::OUTPUT_FORMAT`, `0x44`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 16-bit YUV 4:2:2 `UYVY` (`0x00`).
    Uyvy,
    /// 16-bit YUV 4:2:2 `YUYV` (`0x02`).
    Yuyv,
    /// 16-bit `RGB565` (`0x06`).
    #[default]
    Rgb565,
}

impl PixelFormat {
    /// Returns the `OUTPUT_FORMAT` (`0x44`) register byte.
    pub const fn reg_value(self) -> u8 {
        match self {
            Self::Uyvy => 0x00,
            Self::Yuyv => 0x02,
            Self::Rgb565 => 0x06,
        }
    }
}

/// Built-in GC032A resolution presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// Full VGA `640x480` @ 30.0 FPS (`12 MHz`, `HTS = 800`, `VTS = 500`).
    #[default]
    Vga640x480,
    /// 2x2-subsampled QVGA `320x240` @ 30.0 FPS.
    Qvga320x240,
    /// 4x4-subsampled QQVGA `160x120` @ 30.0 FPS.
    Qqvga160x120,
}

impl Mode {
    /// Returns timing and subsampling metadata at `pixel_rate_hz`.
    pub const fn info_with_clock(self, pixel_rate_hz: u32) -> ModeInfo {
        match self {
            Self::Vga640x480 => ModeInfo {
                width: 640,
                height: 480,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                subsample_reg: 0x00,
            },
            Self::Qvga320x240 => ModeInfo {
                width: 320,
                height: 240,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                subsample_reg: 0x22,
            },
            Self::Qqvga160x120 => ModeInfo {
                width: 160,
                height: 120,
                hblank: DEFAULT_HBLANK,
                default_vblank: DEFAULT_VBLANK,
                min_vblank: MIN_VBLANK,
                pixel_rate_hz,
                subsample_reg: 0x44,
            },
        }
    }

    /// Returns metadata at the nominal `12 MHz` pixel clock.
    pub const fn info(self) -> ModeInfo {
        self.info_with_clock(PIXEL_RATE_12MHZ_HZ)
    }
}

/// Active mode geometry and pixel-clock timing used for pure-integer exposure & FPS math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in lines.
    pub height: u16,
    /// Horizontal blanking in pixel clocks (`HTS = ARRAY_WIDTH + hblank`).
    pub hblank: u16,
    /// Default vertical blanking in lines (`VTS = ARRAY_HEIGHT + vblank`).
    pub default_vblank: u16,
    /// Minimum safe vertical blanking in lines.
    pub min_vblank: u16,
    /// Pixel clock rate in Hz.
    pub pixel_rate_hz: u32,
    /// `SUBSAMPLE_MODE` (`0x54`) register byte (`0x00`, `0x22`, or `0x44`).
    pub subsample_reg: u8,
}

impl ModeInfo {
    /// Horizontal total line length (`ARRAY_WIDTH + hblank`) in pixel clocks.
    pub const fn hts(self) -> u16 {
        ARRAY_WIDTH.saturating_add(self.hblank)
    }

    /// Vertical total size (`ARRAY_HEIGHT + vblank`) in sensor lines.
    pub const fn vts_for_vblank(self, vblank: u16) -> u16 {
        ARRAY_HEIGHT.saturating_add(vblank)
    }

    /// Default vertical total size.
    pub const fn default_vts(self) -> u16 {
        self.vts_for_vblank(self.default_vblank)
    }

    /// Minimum vertical total size.
    pub const fn min_vts(self) -> u16 {
        self.vts_for_vblank(self.min_vblank)
    }

    /// Maximum vertical total size (`ARRAY_HEIGHT + MAX_VBLANK`).
    pub const fn max_vts(self) -> u16 {
        self.vts_for_vblank(MAX_VBLANK)
    }

    /// Converts `exposure_us` microseconds into whole lines clamped to `[EXPOSURE_MIN, EXPOSURE_MAX]`,
    /// using pure 32-bit chunked division (zero `__udivdi3`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        let hts = self.hts();
        if hts == 0 || self.pixel_rate_hz == 0 {
            return EXPOSURE_MIN;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_12MHZ_HZ {
            let num = (exposure_us as u64) * 12u64;
            div_u64_by_u16(num.saturating_add((hts as u64) / 2), hts)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (exposure_us as u64) * 24u64;
            div_u64_by_u16(num.saturating_add((hts as u64) / 2), hts)
        } else {
            let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
            let denom = (hts as u64) * 1_000_000u64;
            div_u64_by_u16(div_u64_by_1_000_000(num.saturating_add(denom / 2)), hts)
        };
        if lines < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if lines > EXPOSURE_MAX as u64 {
            EXPOSURE_MAX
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
        let hts = self.hts() as u64;
        let us = if self.pixel_rate_hz == PIXEL_RATE_12MHZ_HZ {
            let num = (lines as u64) * hts;
            div_u64_by_u16(num.saturating_add(6), 12)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (lines as u64) * hts;
            div_u64_by_u16(num.saturating_add(12), 24)
        } else {
            let num = (lines as u64) * hts * 1_000_000u64;
            div_u64_fallback(num.saturating_add(rate / 2), rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame period in microseconds for a given vertical total size `vts`.
    pub const fn frame_period_us(self, vts: u16) -> u32 {
        self.lines_to_exposure_us(vts)
    }

    /// Returns `(min_vts, max_vts)` valid for this mode (`min_vblank..=MAX_VBLANK`).
    pub const fn vts_limits(self) -> (u16, u16) {
        (self.min_vts(), self.max_vts())
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to [`Self::vts_limits`] (zero floats, zero `__udivdi3`).
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let (min_vts, max_vts) = self.vts_limits();
        let hts = self.hts();
        if hts == 0 || self.pixel_rate_hz == 0 {
            return min_vts;
        }
        let lines = if self.pixel_rate_hz == PIXEL_RATE_12MHZ_HZ {
            let num = (target_period_us as u64) * 12u64;
            div_u64_by_u16(num.saturating_add((hts as u64) / 2), hts)
        } else if self.pixel_rate_hz == PIXEL_RATE_24MHZ_HZ {
            let num = (target_period_us as u64) * 24u64;
            div_u64_by_u16(num.saturating_add((hts as u64) / 2), hts)
        } else {
            let num = (target_period_us as u64) * (self.pixel_rate_hz as u64);
            let denom = (hts as u64) * 1_000_000u64;
            div_u64_by_u16(div_u64_by_1_000_000(num.saturating_add(denom / 2)), hts)
        };
        if lines < min_vts as u64 {
            min_vts
        } else if lines > max_vts as u64 {
            max_vts
        } else {
            lines as u16
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us`, the `VTS - EXPOSURE_MARGIN` hardware margin, and
    /// `EXPOSURE_MAX`.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=min(vts - EXPOSURE_MARGIN, EXPOSURE_MAX)`
    /// and never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_sub = vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_capped = if hw_sub > EXPOSURE_MAX {
            EXPOSURE_MAX
        } else {
            hw_sub
        };
        let hw_max = if hw_capped < EXPOSURE_MIN {
            EXPOSURE_MIN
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
        let mut lines = self.exposure_us_to_lines(capped_us);
        if lines > hw_max {
            lines = hw_max;
        }
        while lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            lines
        }
    }

    /// Maximum safe exposure in microseconds that fits within `vts` minus `vblank_guard_us`,
    /// the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    pub const fn max_exposure_us(self, vts: u16, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(vts, u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }

    /// Frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for `vblank`.
    pub const fn frame_rate_hz_x10(self, vblank: u16) -> u32 {
        let hts = self.hts();
        let vts = self.vts_for_vblank(vblank);
        let denom = (hts as u64) * (vts as u64);
        if denom == 0 {
            return 0;
        }
        let num = (self.pixel_rate_hz as u64) * 10;
        let hz_x10 = div_u64_by_u16(div_u64_by_u16(num.saturating_add(denom / 2), hts), vts);
        if hz_x10 > u32::MAX as u64 {
            u32::MAX
        } else {
            hz_x10 as u32
        }
    }

    /// Maximum achievable frame rate in tenths of a hertz at [`min_vblank`](Self::min_vblank).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vblank)
    }

    /// Computes vertical blanking for target `fps_x10` (`Hz * 10`), clamped to
    /// `[min_vblank, MAX_VBLANK]`.
    pub const fn vblank_for_fps_x10(self, fps_x10: u32) -> Option<u16> {
        let hts = self.hts();
        if fps_x10 == 0 || hts == 0 {
            return None;
        }
        let denom = (hts as u64) * (fps_x10 as u64);
        let num = (self.pixel_rate_hz as u64) * 10;
        let step1 = div_u64_by_u16(num.saturating_add(denom / 2), hts);
        let vts = if fps_x10 <= u16::MAX as u32 {
            div_u64_by_u16(step1, fps_x10 as u16)
        } else {
            div_u64_fallback(step1, fps_x10 as u64)
        };
        let min_vts = self.min_vts() as u64;
        let max_vts = self.max_vts() as u64;
        let clamped_vts = if vts < min_vts {
            min_vts
        } else if vts > max_vts {
            max_vts
        } else {
            vts
        };
        Some((clamped_vts as u16).saturating_sub(ARRAY_HEIGHT))
    }
}

const _: () = {
    let vga = Mode::Vga640x480.info();
    assert!(vga.frame_period_us(vga.default_vts()) == 33_333);
    assert!(vga.budget_capped_exposure_lines(vga.default_vts(), u32::MAX, 0) == 496);
    assert!(vga.max_exposure_us(vga.default_vts(), 0) == 33_067);
    assert!(vga.max_exposure_us(vga.default_vts(), 2_000) <= 31_333);
    assert!(vga.budget_capped_exposure_lines(vga.default_vts(), 20_000, u32::MAX) == EXPOSURE_MIN);

    let qvga = Mode::Qvga320x240.info();
    assert!(qvga.frame_period_us(qvga.default_vts()) == 33_333);
    let qqvga = Mode::Qqvga160x120.info();
    assert!(qqvga.frame_period_us(qqvga.default_vts()) == 33_333);

    let vga24 = Mode::Vga640x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
    assert!(vga24.frame_period_us(vga24.default_vts()) == 16_667);
    assert!(vga24.budget_capped_exposure_lines(vga24.default_vts(), u32::MAX, 0) == 496);
    assert!(vga24.max_exposure_us(vga24.default_vts(), 0) == 16_533);
    assert!(vga24.max_exposure_us(vga24.default_vts(), 1_500) <= 15_167);
};

/// Static sensor hardware configuration for [`Gc032a::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SensorConfig {
    /// 7-bit I2C address (`0x21` default).
    pub address: u8,
    /// Pixel clock rate in Hz (default `12_000_000`).
    pub pixel_rate_hz: u32,
    /// Output pixel format (`Uyvy`, `Yuyv`, or `Rgb565`).
    pub format: PixelFormat,
    /// Output bus interface (`Dvp` or `Spi`).
    pub interface: InterfaceMode,
    /// Initial horizontal mirror.
    pub hflip: bool,
    /// Initial vertical flip.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
            format: PixelFormat::Rgb565,
            interface: InterfaceMode::Dvp,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Creates a config with custom 7-bit I2C `address` and `12 MHz` RGB565 DVP defaults.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
            format: PixelFormat::Rgb565,
            interface: InterfaceMode::Dvp,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets the output [`PixelFormat`].
    pub const fn with_format(mut self, format: PixelFormat) -> Self {
        self.format = format;
        self
    }

    /// Sets the pixel transport [`InterfaceMode`] (`Dvp` or `Spi`).
    pub const fn with_interface(mut self, interface: InterfaceMode) -> Self {
        self.interface = interface;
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

/// Converts a Q8.8 linear gain multiplier (`256` = `1.0x`, `512` = `2.0x`, `1020` = `3.984x`) into
/// a GC032A `GLOBAL_GAIN` (`0xB0`) register code (`0x40..=0xFF`, Q6 format `code / 64`).
pub const fn gain_q8_to_reg(gain_q8: u16) -> u8 {
    let rounded = (gain_q8 as u32 + 2) >> 2;
    if rounded < GAIN_MIN as u32 {
        GAIN_MIN
    } else if rounded > GAIN_MAX as u32 {
        GAIN_MAX
    } else {
        rounded as u8
    }
}

/// Converts a GC032A `GLOBAL_GAIN` (`0xB0`) code (`0x40..=0xFF`) back into Q8.8 linear gain.
pub const fn gain_reg_to_q8(code: u8) -> u16 {
    let clamped = if code < GAIN_MIN { GAIN_MIN } else { code };
    (clamped as u16) << 2
}

/// Generic GalaxyCore GC032A VGA DVP / SPI CMOS image sensor driver.
#[derive(Debug)]
pub struct Gc032a<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode: ModeInfo,
    format: PixelFormat,
    active_page: Option<Page>,
    vblank: u16,
    exposure_lines: u16,
    gain_reg: u8,
    aec_enabled: bool,
    hflip: bool,
    vflip: bool,
    colorbar: bool,
    streaming: bool,
}

impl<I> Gc032a<I> {
    /// Creates a new driver on `bus` with `config` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77` or
    /// `config.pixel_rate_hz == 0`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) || config.pixel_rate_hz == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode = Mode::Vga640x480.info_with_clock(config.pixel_rate_hz);
        Ok(Self {
            bus,
            config,
            configured: false,
            mode,
            format: config.format,
            active_page: None,
            vblank: mode.default_vblank,
            exposure_lines: mode.default_vts().saturating_sub(EXPOSURE_MARGIN),
            gain_reg: GAIN_MIN,
            aec_enabled: false,
            hflip: config.hflip,
            vflip: config.vflip,
            colorbar: false,
            streaming: false,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x21`, 12 MHz RGB565 DVP defaults).
    pub const fn with_default_address(bus: I) -> Self {
        let mode = Mode::Vga640x480.info();
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                pixel_rate_hz: PIXEL_RATE_12MHZ_HZ,
                format: PixelFormat::Rgb565,
                interface: InterfaceMode::Dvp,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode,
            format: PixelFormat::Rgb565,
            active_page: None,
            vblank: mode.default_vblank,
            exposure_lines: mode.default_vts() - EXPOSURE_MARGIN,
            gain_reg: GAIN_MIN,
            aec_enabled: false,
            hflip: false,
            vflip: false,
            colorbar: false,
            streaming: false,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the configured [`InterfaceMode`].
    pub const fn interface(&self) -> InterfaceMode {
        self.config.interface
    }

    /// Returns the active [`ModeInfo`].
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode
    }

    /// Returns the active [`PixelFormat`].
    pub const fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// Returns the current vertical blanking in lines.
    pub const fn vblank(&self) -> u16 {
        self.vblank
    }

    /// Returns the current vertical total lines (`ARRAY_HEIGHT + vblank`).
    pub const fn vts(&self) -> u16 {
        self.mode.vts_for_vblank(self.vblank)
    }

    /// Pure-integer active frame period in microseconds for the current mode and `VTS`.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode.frame_period_us(self.vts())
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode.max_exposure_us(self.vts(), vblank_guard_us)
    }

    /// Returns the current 12-bit exposure in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the current `GLOBAL_GAIN` (`0xB0`) register byte.
    pub const fn gain_reg(&self) -> u8 {
        self.gain_reg
    }

    /// Returns whether on-chip AEC is enabled.
    pub const fn aec_enabled(&self) -> bool {
        self.aec_enabled
    }

    /// Returns whether horizontal mirror is enabled.
    pub const fn hflip(&self) -> bool {
        self.hflip
    }

    /// Returns whether vertical flip is enabled.
    pub const fn vflip(&self) -> bool {
        self.vflip
    }

    /// Returns whether color bar test pattern is enabled.
    pub const fn colorbar(&self) -> bool {
        self.colorbar
    }

    /// Returns whether pixel output streaming is active.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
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
        let max = self
            .vts()
            .saturating_sub(EXPOSURE_MARGIN)
            .clamp(EXPOSURE_MIN, EXPOSURE_MAX);
        lines.clamp(EXPOSURE_MIN, max)
    }

    const fn cisctl_byte(&self) -> u8 {
        let mut v = reg::CISCTL_BASE;
        if self.hflip {
            v |= reg::CISCTL_HFLIP;
        }
        if self.vflip {
            v |= reg::CISCTL_VFLIP;
        }
        v
    }
}

impl<I> SensorTimingInfo for Gc032a<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode.pixel_rate_hz {
            PIXEL_RATE_12MHZ_HZ => (24_000_000, 1, 1, 2),
            PIXEL_RATE_24MHZ_HZ => (24_000_000, 1, 1, 1),
            rate => (rate, 1, 1, 1),
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: self.mode.hts(),
            vts: self.vts(),
            active_height: self.mode.height,
            bpp: 16,
            lanes: 1,
        }
    }
}

impl<I: I2c> Gc032a<I> {
    /// Selects register bank `page` via `0xFE` when not already cached.
    pub fn select_page(&mut self, page: Page) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_raw(reg::PAGE_SELECT, page as u8)?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Reads the 16-bit chip ID (`0xF0`/`0xF1` on Page 0).
    pub fn chip_id(&mut self) -> Result<u16> {
        self.select_page(Page::P0)?;
        let hi = self.read_raw(reg::CHIP_ID_H)?;
        let lo = self.read_raw(reg::CHIP_ID_L)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Verifies [`CHIP_ID`] (`0x232A`), returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        if id != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues software reset (`0xFE = 0x80`), waits 10 ms, and resets cached page to `Page::P0`.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_raw(reg::PAGE_SELECT, reg::SOFT_RESET)?;
        self.configured = false;
        self.active_page = None;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        self.select_page(Page::P0)?;
        Ok(())
    }

    /// Probes, soft-resets, configures window, subsampling, blanking, format, interface, flips,
    /// manual exposure/gain, and leaves output pads in standby (`streaming = false`).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        let info = mode.info_with_clock(self.config.pixel_rate_hz);
        self.mode = info;
        self.vblank = info.default_vblank;
        self.exposure_lines = self.clamped_exposure(info.default_vts() - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.aec_enabled = false;
        self.colorbar = false;
        self.streaming = false;

        self.write_p0(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)?;
        self.write_p0_u12(reg::HB_H, info.hblank)?;
        self.write_p0_u12(reg::VB_H, self.vblank)?;
        self.write_p0_u12(reg::ROW_START_H, 0)?;
        self.write_p0_u12(reg::COL_START_H, 0)?;
        self.write_p0_u12(reg::WIN_HEIGHT_H, ARRAY_HEIGHT)?;
        self.write_p0_u12(reg::WIN_WIDTH_H, ARRAY_WIDTH)?;
        self.write_p0(reg::SUBSAMPLE_MODE, info.subsample_reg)?;
        self.write_p0(reg::OUTPUT_FORMAT, self.format.reg_value())?;
        self.write_p0(reg::CISCTL_MODE1, self.cisctl_byte())?;
        self.write_p0(reg::AEC_EN, 0x00)?;
        self.write_p0_u12(reg::EXPOSURE_H, self.exposure_lines)?;
        self.write_p0(reg::GLOBAL_GAIN, self.gain_reg)?;
        self.write_p0(reg::DEBUG_MODE, 0x00)?;

        self.select_page(Page::P3)?;
        self.write_raw(reg::P3_SPI_CTRL, self.config.interface.p3_spi_ctrl())?;
        self.select_page(Page::P0)?;
        self.configured = true;
        Ok(())
    }

    /// Probes, soft-resets, replays a caller-supplied paged register table verbatim, applies
    /// `mode` metadata & flips, and leaves output pads in standby.
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        mode: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        self.probe()?;
        self.soft_reset(delay)?;
        for entry in table {
            self.select_page(entry.page)?;
            self.write_raw(entry.reg, entry.val)?;
        }
        self.mode = mode;
        self.vblank = mode.default_vblank.clamp(mode.min_vblank, MAX_VBLANK);
        self.exposure_lines = self.clamped_exposure(self.vts().saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_p0(reg::CISCTL_MODE1, self.cisctl_byte())?;
        self.write_p0(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)?;
        self.configured = true;
        Ok(())
    }

    /// Enables DVP or SPI output pads (`PAD_OUTPUT_EN`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_p0(reg::PAD_OUTPUT_EN, self.config.interface.pad_on_byte())?;
        self.streaming = true;
        Ok(())
    }

    /// Tri-states output pads into standby (`PAD_OUTPUT_EN = 0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_p0(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)?;
        self.streaming = false;
        Ok(())
    }

    /// Updates output [`PixelFormat`] (`OUTPUT_FORMAT`, `0x44`).
    pub fn set_pixel_format(&mut self, format: PixelFormat) -> Result<()> {
        self.write_p0(reg::OUTPUT_FORMAT, format.reg_value())?;
        self.format = format;
        Ok(())
    }

    /// Sets vertical blanking (`0x07`/`0x08`), clamped to `[mode.min_vblank, MAX_VBLANK]`,
    /// re-clamping exposure if `VTS` shrinks.
    pub fn set_vblank(&mut self, vblank: u16) -> Result<u16> {
        let clamped = vblank.clamp(self.mode.min_vblank, MAX_VBLANK);
        self.write_p0_u12(reg::VB_H, clamped)?;
        self.vblank = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_p0_u12(reg::EXPOSURE_H, exp)?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Adjusts vertical blanking for target `fps_x10` (`Hz * 10`, e.g. `150` = `15.0 fps`).
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vb = self
            .mode
            .vblank_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vblank(target_vb)?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Sets 12-bit manual exposure in whole lines (`0x03`/`0x04`).
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_p0_u12(reg::EXPOSURE_H, clamped)?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets manual exposure in microseconds, returning whole lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets manual exposure in microseconds, strictly capped inside the active frame period minus
    /// `vblank_guard_us`, the hardware `VTS - EXPOSURE_MARGIN` margin, and `EXPOSURE_MAX`.
    /// Returns written lines.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .mode
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Sets raw `GLOBAL_GAIN` (`0xB0`) register byte, clamped to `[GAIN_MIN, GAIN_MAX]`.
    pub fn set_gain_reg(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(GAIN_MIN, GAIN_MAX);
        self.write_p0(reg::GLOBAL_GAIN, clamped)?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Sets analog gain from Q8.8 multiplier (`256` = `1.0x`), returning effective Q8.8 gain.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_reg(gain_q8);
        self.set_gain_reg(code)?;
        Ok(gain_reg_to_q8(code))
    }

    /// Enables or disables on-chip automatic exposure (`AEC_EN`, `0xB6`).
    pub fn set_aec_enabled(&mut self, enabled: bool) -> Result<()> {
        self.write_p0(reg::AEC_EN, u8::from(enabled))?;
        self.aec_enabled = enabled;
        Ok(())
    }

    /// Enables or disables horizontal mirror (`CISCTL_MODE1` bit 0) with rollback on error.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self.write_p0(reg::CISCTL_MODE1, self.cisctl_byte());
        if res.is_err() {
            self.hflip = prev;
        }
        res
    }

    /// Enables or disables vertical flip (`CISCTL_MODE1` bit 1) with rollback on error.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        let prev = self.vflip;
        self.vflip = flip;
        let res = self.write_p0(reg::CISCTL_MODE1, self.cisctl_byte());
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Enables or disables the built-in color bar test pattern (`DEBUG_MODE`, `0x4C`).
    pub fn set_colorbar(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled { reg::DEBUG_COLORBAR } else { 0x00 };
        self.write_p0(reg::DEBUG_MODE, val)?;
        self.colorbar = enabled;
        Ok(())
    }

    /// Reads one 8-bit register on the currently selected page.
    pub fn read_raw(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to `register` on the currently selected page.
    pub fn write_raw(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .map_err(i2c_status)
    }

    fn write_p0(&mut self, register: u8, value: u8) -> Result<()> {
        self.select_page(Page::P0)?;
        self.write_raw(register, value)
    }

    fn write_p0_u12(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        self.select_page(Page::P0)?;
        let masked = value & 0x0FFF;
        self.write_raw(hi_reg, (masked >> 8) as u8)?;
        self.write_raw(hi_reg + 1, (masked & 0xFF) as u8)
    }
}

impl<I: I2c> CameraControl for Gc032a<I> {
    fn stream_on(&mut self) -> Result<()> {
        Gc032a::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Gc032a::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Gc032a::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Gc032a::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Gc032a::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Gc032a::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Gc032a::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Gc032a<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc032a::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc032a::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc032a::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Gc032a<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Gc032a::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_vb = self.set_vblank(clamped.saturating_sub(ARRAY_HEIGHT))?;
        Ok(self.mode.vts_for_vblank(applied_vb))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Gc032a<I> {
    /// Async twin of [`select_page`](Self::select_page).
    pub async fn select_page_async(&mut self, page: Page) -> Result<()> {
        if self.active_page == Some(page) {
            return Ok(());
        }
        self.write_raw_async(reg::PAGE_SELECT, page as u8).await?;
        self.active_page = Some(page);
        Ok(())
    }

    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        self.select_page_async(Page::P0).await?;
        let hi = self.read_raw_async(reg::CHIP_ID_H).await?;
        let lo = self.read_raw_async(reg::CHIP_ID_L).await?;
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
        self.write_raw_async(reg::PAGE_SELECT, reg::SOFT_RESET)
            .await?;
        self.configured = false;
        self.active_page = None;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        self.select_page_async(Page::P0).await?;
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
        self.vblank = info.default_vblank;
        self.exposure_lines = self.clamped_exposure(info.default_vts() - EXPOSURE_MARGIN);
        self.gain_reg = GAIN_MIN;
        self.aec_enabled = false;
        self.colorbar = false;
        self.streaming = false;

        self.write_p0_async(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)
            .await?;
        self.write_p0_u12_async(reg::HB_H, info.hblank).await?;
        self.write_p0_u12_async(reg::VB_H, self.vblank).await?;
        self.write_p0_u12_async(reg::ROW_START_H, 0).await?;
        self.write_p0_u12_async(reg::COL_START_H, 0).await?;
        self.write_p0_u12_async(reg::WIN_HEIGHT_H, ARRAY_HEIGHT)
            .await?;
        self.write_p0_u12_async(reg::WIN_WIDTH_H, ARRAY_WIDTH)
            .await?;
        self.write_p0_async(reg::SUBSAMPLE_MODE, info.subsample_reg)
            .await?;
        self.write_p0_async(reg::OUTPUT_FORMAT, self.format.reg_value())
            .await?;
        self.write_p0_async(reg::CISCTL_MODE1, self.cisctl_byte())
            .await?;
        self.write_p0_async(reg::AEC_EN, 0x00).await?;
        self.write_p0_u12_async(reg::EXPOSURE_H, self.exposure_lines)
            .await?;
        self.write_p0_async(reg::GLOBAL_GAIN, self.gain_reg).await?;
        self.write_p0_async(reg::DEBUG_MODE, 0x00).await?;

        self.select_page_async(Page::P3).await?;
        self.write_raw_async(reg::P3_SPI_CTRL, self.config.interface.p3_spi_ctrl())
            .await?;
        self.select_page_async(Page::P0).await?;
        self.configured = true;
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
            self.select_page_async(entry.page).await?;
            self.write_raw_async(entry.reg, entry.val).await?;
        }
        self.mode = mode;
        self.vblank = mode.default_vblank.clamp(mode.min_vblank, MAX_VBLANK);
        self.exposure_lines = self.clamped_exposure(self.vts().saturating_sub(EXPOSURE_MARGIN));
        self.gain_reg = GAIN_MIN;
        self.streaming = false;
        self.write_p0_async(reg::CISCTL_MODE1, self.cisctl_byte())
            .await?;
        self.write_p0_async(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)
            .await?;
        self.configured = true;
        Ok(())
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_p0_async(reg::PAD_OUTPUT_EN, self.config.interface.pad_on_byte())
            .await?;
        self.streaming = true;
        Ok(())
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_p0_async(reg::PAD_OUTPUT_EN, reg::PAD_STANDBY)
            .await?;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: PixelFormat) -> Result<()> {
        self.write_p0_async(reg::OUTPUT_FORMAT, format.reg_value())
            .await?;
        self.format = format;
        Ok(())
    }

    /// Async twin of [`set_vblank`](Self::set_vblank).
    pub async fn set_vblank_async(&mut self, vblank: u16) -> Result<u16> {
        let clamped = vblank.clamp(self.mode.min_vblank, MAX_VBLANK);
        self.write_p0_u12_async(reg::VB_H, clamped).await?;
        self.vblank = clamped;
        let exp = self.clamped_exposure(self.exposure_lines);
        if exp != self.exposure_lines {
            self.write_p0_u12_async(reg::EXPOSURE_H, exp).await?;
            self.exposure_lines = exp;
        }
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vb = self
            .mode
            .vblank_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_vblank_async(target_vb).await?;
        Ok(self.mode.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = self.clamped_exposure(lines);
        self.write_p0_u12_async(reg::EXPOSURE_H, clamped).await?;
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
            .budget_capped_exposure_lines(self.vts(), desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_reg`](Self::set_gain_reg).
    pub async fn set_gain_reg_async(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(GAIN_MIN, GAIN_MAX);
        self.write_p0_async(reg::GLOBAL_GAIN, clamped).await?;
        self.gain_reg = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let code = gain_q8_to_reg(gain_q8);
        self.set_gain_reg_async(code).await?;
        Ok(gain_reg_to_q8(code))
    }

    /// Async twin of [`set_aec_enabled`](Self::set_aec_enabled).
    pub async fn set_aec_enabled_async(&mut self, enabled: bool) -> Result<()> {
        self.write_p0_async(reg::AEC_EN, u8::from(enabled)).await?;
        self.aec_enabled = enabled;
        Ok(())
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        let prev = self.hflip;
        self.hflip = flip;
        let res = self
            .write_p0_async(reg::CISCTL_MODE1, self.cisctl_byte())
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
            .write_p0_async(reg::CISCTL_MODE1, self.cisctl_byte())
            .await;
        if res.is_err() {
            self.vflip = prev;
        }
        res
    }

    /// Async twin of [`set_colorbar`](Self::set_colorbar).
    pub async fn set_colorbar_async(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled { reg::DEBUG_COLORBAR } else { 0x00 };
        self.write_p0_async(reg::DEBUG_MODE, val).await?;
        self.colorbar = enabled;
        Ok(())
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self, register: u8) -> Result<u8> {
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`write_raw`](Self::write_raw).
    pub async fn write_raw_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.config.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn write_p0_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        self.write_raw_async(register, value).await
    }

    async fn write_p0_u12_async(&mut self, hi_reg: u8, value: u16) -> Result<()> {
        self.select_page_async(Page::P0).await?;
        let masked = value & 0x0FFF;
        self.write_raw_async(hi_reg, (masked >> 8) as u8).await?;
        self.write_raw_async(hi_reg + 1, (masked & 0xFF) as u8)
            .await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Gc032a<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Gc032a::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Gc032a::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Gc032a::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Gc032a::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Gc032a::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Gc032a::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Gc032a::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Gc032a<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Gc032a::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Gc032a::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Gc032a::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Gc032a<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        self.mode.vts_limits()
    }

    fn current_vts(&self) -> u16 {
        self.vts()
    }

    fn frame_period_us(&self) -> u32 {
        Gc032a::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        let (min_vts, max_vts) = self.mode.vts_limits();
        let clamped = vts.clamp(min_vts, max_vts);
        let applied_vb = self
            .set_vblank_async(clamped.saturating_sub(ARRAY_HEIGHT))
            .await?;
        Ok(self.mode.vts_for_vblank(applied_vb))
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
    fn mode_fps_exposure_and_q6_gain_are_exact_integer() {
        let vga = Mode::Vga640x480.info();
        assert_eq!(vga.hts(), 800);
        assert_eq!(vga.default_vts(), 500);
        // 12_000_000 / (800 * 500) = 30.0 fps -> 300
        assert_eq!(vga.frame_rate_hz_x10(vga.default_vblank), 300);
        // 15.0 fps -> vts = 1000 -> vblank = 520
        assert_eq!(vga.vblank_for_fps_x10(150), Some(520));
        assert_eq!(vga.frame_rate_hz_x10(520), 150);
        assert_eq!(vga.vblank_for_fps_x10(0), None);

        // Exposure: 150 lines @ 800 / 12 MHz = 10_000 us exact
        assert_eq!(vga.lines_to_exposure_us(150), 10_000);
        assert_eq!(vga.exposure_us_to_lines(10_000), 150);

        // 24 MHz fast path: 150 lines @ 800 / 24 MHz = 5_000 us exact
        let vga24 = Mode::Vga640x480.info_with_clock(PIXEL_RATE_24MHZ_HZ);
        assert_eq!(vga24.lines_to_exposure_us(150), 5_000);
        assert_eq!(vga24.exposure_us_to_lines(5_000), 150);

        // Q6 linear gain (0x40 = 1.0x, 0x80 = 2.0x, 0xFF = 3.984x)
        assert_eq!(gain_q8_to_reg(0), GAIN_MIN);
        assert_eq!(gain_q8_to_reg(256), 0x40);
        assert_eq!(gain_q8_to_reg(512), 0x80);
        assert_eq!(gain_q8_to_reg(768), 0xC0);
        assert_eq!(gain_q8_to_reg(u16::MAX), GAIN_MAX);
        assert_eq!(gain_reg_to_q8(0x40), 256);
        assert_eq!(gain_reg_to_q8(0x80), 512);
        assert_eq!(gain_reg_to_q8(0xFF), 1_020);
    }

    #[test]
    fn frame_period_and_budget_capped_exposure_cover_all_modes_and_clocks() {
        for mode in [Mode::Vga640x480, Mode::Qvga320x240, Mode::Qqvga160x120] {
            for clock in [PIXEL_RATE_12MHZ_HZ, PIXEL_RATE_24MHZ_HZ] {
                let info = mode.info_with_clock(clock);
                let vts = info.default_vts();
                let period_us = info.frame_period_us(vts);
                let expected_period = if clock == PIXEL_RATE_12MHZ_HZ {
                    33_333
                } else {
                    16_667
                };
                assert_eq!(period_us, expected_period);

                let lines_0 = info.budget_capped_exposure_lines(vts, u32::MAX, 0);
                assert_eq!(lines_0, vts - EXPOSURE_MARGIN);
                assert_eq!(
                    info.max_exposure_us(vts, 0),
                    info.lines_to_exposure_us(lines_0)
                );

                let guard_us = 2_000;
                let lines_guarded = info.budget_capped_exposure_lines(vts, 100_000, guard_us);
                let actual_us = info.lines_to_exposure_us(lines_guarded);
                assert!(actual_us <= period_us - guard_us);
                assert_eq!(info.max_exposure_us(vts, guard_us), actual_us);

                let small_lines = info.budget_capped_exposure_lines(vts, 5_000, guard_us);
                assert_eq!(small_lines, info.exposure_us_to_lines(5_000));

                assert_eq!(
                    info.budget_capped_exposure_lines(vts, 10_000, period_us + 100),
                    EXPOSURE_MIN
                );
                assert_eq!(
                    info.budget_capped_exposure_lines(2, 10_000, 0),
                    EXPOSURE_MIN
                );
            }
        }
    }
}
