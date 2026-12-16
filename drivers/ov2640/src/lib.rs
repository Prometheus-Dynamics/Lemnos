//! Generic, board-agnostic OmniVision OV2640 2 MP DVP CMOS camera driver over dual-bank
//! I2C / SCCB (`0x30`, DSP bank `0x00` and Sensor bank `0x01` selected via `0xFF`).
//!
//! Status: `untested on board`.
//!
//! Supports standard DVP output framesizes (`QQVGA` 160x120, `QVGA` 320x240, `VGA` 640x480,
//! `SVGA` 800x600, `UXGA` 1600x1200), output pixel formats (`RGB565`, `YUV422`, `JPEG`,
//! `Grayscale`), JPEG quality (`QS`), auto/manual exposure (16-bit AEC packed across
//! `REG45`/`AEC`/`COM1`) and gain (`GAIN` `0x00`), horizontal mirror & vertical flip (`REG04`),
//! color-bar test pattern (`COM7`), sleep/wake (`COM2`), and custom bank-switched register tables
//! via [`Ov2640::write_table`]. Operates purely in `#![no_std]` with pure 32-bit integer
//! arithmetic, zero floating-point codegen, zero 64-bit divisions, and zero steady-state heap
//! allocations.
//!
//! Dual-bank register map (`BANK_SEL = 0xFF`), product/manufacturer IDs (`PID = 0x26`,
//! `VER = 0x41`/`0x42`, `MID = 0x7FA2`), CIF/SVGA/UXGA sensor tables, DSP window/zoom scaling
//! (`ZMOW`/`ZMOH`/`ZMHH`), `IMAGE_MODE` (`0xDA`) formats, SDE monochrome configuration, and
//! exposure/gain packing are transcribed from the OmniVision OV2640 Datasheet (Rev. 2.2) and
//! open-source `espressif/esp32-camera` (`sensors/ov2640.c`, `sensors/private_include/ov2640_regs.h`,
//! `sensors/private_include/ov2640_settings.h`).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::AsyncBudgetCappedExposure;
pub use lemnos_contract_camera_sensor::BudgetCappedExposure;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C / SCCB address of the OmniVision OV2640 (`0x30`; 8-bit `0x60`/`0x61`).
pub const DEFAULT_ADDRESS: u8 = 0x30;

/// Expected Sensor-bank Product ID high byte (`reg::sensor::PID` `0x0A` = `0x26`).
pub const PID_VALUE: u8 = 0x26;
/// Valid Sensor-bank Product Version low bytes (`reg::sensor::VER` `0x0B`: `0x41` or `0x42`).
pub const VER_REV_A: u8 = 0x41;
pub const VER_REV_B: u8 = 0x42;
/// Expected OmniVision Manufacturer ID (`MIDH` `0x1C` = `0x7F`, `MIDL` `0x1D` = `0xA2`).
pub const MANUFACTURER_ID: u16 = 0x7FA2;

/// Minimum JPEG quantization scale (highest quality; `QS` reg `0x44`).
pub const JPEG_QUALITY_MIN: u8 = 4;
/// Maximum JPEG quantization scale (highest compression; `QS` reg `0x44`).
pub const JPEG_QUALITY_MAX: u8 = 63;
/// Default JPEG quantization scale (`12`).
pub const JPEG_QUALITY_DEFAULT: u8 = 12;

/// Minimum manual exposure in whole sensor lines.
pub const EXPOSURE_MIN: u16 = 1;
/// Required margin between sensor `VTS` and maximum manual exposure in whole lines (`4`).
pub const EXPOSURE_MARGIN: u16 = 4;
/// Maximum manual 16-bit exposure value (`REG45[5:0] | AEC[7:0] | COM1[1:0]`).
pub const EXPOSURE_MAX: u16 = 0xFFFF;
/// Maximum manual 8-bit AGC gain register code (`GAIN` `0x00`).
pub const GAIN_MAX: u8 = 0xFF;

/// Soft-reset settle time in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// Dual-bank register selector (`0xFF`, accessible from both banks).
pub const REG_BANK_SEL: u8 = 0xFF;

/// OV2640 register bank selected via [`REG_BANK_SEL`] (`0xFF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Bank {
    /// DSP, JPEG, output sizing, and pixel format registers (`0xFF = 0x00`).
    Dsp = 0x00,
    /// Image sensor array, timing, AEC/AGC, flips, and chip ID registers (`0xFF = 0x01`).
    Sensor = 0x01,
}

/// OV2640 register maps split by bank (OV2640 Datasheet Rev. 2.2 / `esp32-camera` `ov2640_regs.h`).
pub mod reg {
    /// DSP bank (`Bank::Dsp`, `0xFF = 0x00`) registers.
    pub mod dsp {
        /// DSP bypass (`0x00` = DSP active, `0x01` = bypass).
        pub const R_BYPASS: u8 = 0x05;
        /// JPEG quantization scale (`4..=63`, lower = higher quality).
        pub const QS: u8 = 0x44;
        /// CTRLI (LP_DP, ROUND, V/H dividers).
        pub const CTRLI: u8 = 0x50;
        /// Horizontal input size (`HSIZE[7:0]`).
        pub const HSIZE: u8 = 0x51;
        /// Vertical input size (`VSIZE[7:0]`).
        pub const VSIZE: u8 = 0x52;
        /// X offset low byte.
        pub const XOFFL: u8 = 0x53;
        /// Y offset low byte.
        pub const YOFFL: u8 = 0x54;
        /// VHYX high bits for HSIZE/VSIZE/XOFF/YOFF.
        pub const VHYX: u8 = 0x55;
        /// DPRP.
        pub const DPRP: u8 = 0x56;
        /// TEST (`HSIZE[9]` bit 7).
        pub const TEST: u8 = 0x57;
        /// Zoom output width low byte (`OUTW[7:0] = width / 4`).
        pub const ZMOW: u8 = 0x5A;
        /// Zoom output height low byte (`OUTH[7:0] = height / 4`).
        pub const ZMOH: u8 = 0x5B;
        /// Zoom output high bits (`OUTH[8]` bit 2, `OUTW[9:8]` bits `[1:0]`).
        pub const ZMHH: u8 = 0x5C;
        /// SDE indirect address register.
        pub const BPADDR: u8 = 0x7C;
        /// SDE indirect data register.
        pub const BPDATA: u8 = 0x7D;
        /// CTRL2 (`DCW`, `SDE`, `UV_ADJ`, `UV_AVG`).
        pub const CTRL2: u8 = 0x86;
        /// CTRL3 (`BPC`, `WPC`).
        pub const CTRL3: u8 = 0x87;
        /// SIZEL (`HSIZE8`/`VSIZE8` low bits).
        pub const SIZEL: u8 = 0x8C;
        /// HSIZE8 (`input_width / 8`).
        pub const HSIZE8: u8 = 0xC0;
        /// VSIZE8 (`input_height / 8`).
        pub const VSIZE8: u8 = 0xC1;
        /// CTRL0 (AEC, AWB, gamma, YUV/RGB pipeline enables).
        pub const CTRL0: u8 = 0xC2;
        /// CTRL1.
        pub const CTRL1: u8 = 0xC3;
        /// DVP clock divider / auto mode (`R_DVP_SP`).
        pub const R_DVP_SP: u8 = 0xD3;
        /// Output pixel format (`0x00` YUV422, `0x08` RGB565, `0x10` JPEG).
        pub const IMAGE_MODE: u8 = 0xDA;
        /// DSP/DVP/JPEG soft-reset bitmask (`0x00` normal, `0x04` DVP reset).
        pub const RESET: u8 = 0xE0;

        /// `CTRL2` bit 5: enable Special Digital Effects (used for monochrome/grayscale).
        pub const CTRL2_SDE_EN: u8 = 0x20;
        /// `IMAGE_MODE` value for YUV422 output.
        pub const IMAGE_MODE_YUV422: u8 = 0x00;
        /// `IMAGE_MODE` value for RGB565 output.
        pub const IMAGE_MODE_RGB565: u8 = 0x08;
        /// `IMAGE_MODE` value for JPEG output.
        pub const IMAGE_MODE_JPEG: u8 = 0x10;
    }

    /// Sensor bank (`Bank::Sensor`, `0xFF = 0x01`) registers.
    pub mod sensor {
        /// AGC gain control (`0x00..=0xFF`).
        pub const GAIN: u8 = 0x00;
        /// Common control 1 (`AEC[1:0]` in bits `[1:0]`).
        pub const COM1: u8 = 0x03;
        /// Register 04 (`bit 7` horizontal mirror, `bit 6` vertical flip).
        pub const REG04: u8 = 0x04;
        /// Common control 2 (`bit 4` standby/sleep, bits `[1:0]` output drive).
        pub const COM2: u8 = 0x09;
        /// Product ID MSB (`0x26`).
        pub const PID: u8 = 0x0A;
        /// Product ID LSB / version (`0x41` or `0x42`).
        pub const VER: u8 = 0x0B;
        /// Exposure middle bits (`AEC[9:2]`).
        pub const AEC: u8 = 0x10;
        /// Internal clock prescaler (`CLKRC`).
        pub const CLKRC: u8 = 0x11;
        /// Common control 7 (`0x80` SRST, resolution mode bits, `0x02` color bar).
        pub const COM7: u8 = 0x12;
        /// Common control 8 (`0x04` AGC enable, `0x01` AEC enable).
        pub const COM8: u8 = 0x13;
        /// Common control 9.
        pub const COM9: u8 = 0x14;
        /// Common control 10 (PCLK/HREF/VSYNC polarity).
        pub const COM10: u8 = 0x15;
        /// Horizontal window start MSB.
        pub const HSTART: u8 = 0x17;
        /// Horizontal window stop MSB.
        pub const HSTOP: u8 = 0x18;
        /// Vertical window start MSB.
        pub const VSTART: u8 = 0x19;
        /// Vertical window stop MSB.
        pub const VSTOP: u8 = 0x1A;
        /// Manufacturer ID high byte (`0x7F`).
        pub const MIDH: u8 = 0x1C;
        /// Manufacturer ID low byte (`0xA2`).
        pub const MIDL: u8 = 0x1D;
        /// Windowing LSBs (`REG32`).
        pub const REG32: u8 = 0x32;
        /// Clock/PLL multiplier (`FLL` / `CLK`).
        pub const REG3D: u8 = 0x3D;
        /// Exposure MSBs (`AEC[15:10]` in bits `[5:0]`).
        pub const REG45: u8 = 0x45;

        /// `REG04` bit 7: horizontal mirror.
        pub const REG04_HFLIP: u8 = 0x80;
        /// `REG04` bit 6: vertical flip.
        pub const REG04_VFLIP: u8 = 0x40;
        /// `COM2` bit 4: soft standby / power-down.
        pub const COM2_STANDBY: u8 = 0x10;
        /// `COM7` bit 7: software reset.
        pub const COM7_SRST: u8 = 0x80;
        /// `COM7` resolution select: UXGA (`1600x1200`).
        pub const COM7_RES_UXGA: u8 = 0x00;
        /// `COM7` resolution select: SVGA (`800x600`).
        pub const COM7_RES_SVGA: u8 = 0x40;
        /// `COM7` resolution select: CIF (`400x296`).
        pub const COM7_RES_CIF: u8 = 0x10;
        /// `COM7` bit 1: color-bar test pattern enable.
        pub const COM7_COLOR_BAR: u8 = 0x02;
        /// `COM8` bit 2: automatic gain control enable.
        pub const COM8_AGC_EN: u8 = 0x04;
        /// `COM8` bit 0: automatic exposure control enable.
        pub const COM8_AEC_EN: u8 = 0x01;
    }
}

/// One `(register, value)` entry for OV2640 register tables (use [`REG_BANK_SEL`] `0xFF` to switch
/// banks inline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 8-bit register address within the active bank.
    pub reg: u8,
    /// 8-bit value to write.
    pub val: u8,
}

impl RegVal {
    /// Creates one register-value entry.
    pub const fn new(reg: u8, val: u8) -> Self {
        Self { reg, val }
    }
}

/// Standard OV2640 output frame sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FrameSize {
    /// `160 x 120` (QQVGA, CIF sensor readout + DSP scale).
    Qqvga,
    /// `320 x 240` (QVGA, CIF sensor readout + DSP scale).
    #[default]
    Qvga,
    /// `640 x 480` (VGA, SVGA sensor readout + DSP scale).
    Vga,
    /// `800 x 600` (SVGA, native SVGA sensor readout).
    Svga,
    /// `1600 x 1200` (UXGA, full 2 MP sensor readout).
    Uxga,
}

impl FrameSize {
    /// Output width in pixels.
    pub const fn width(self) -> u16 {
        match self {
            Self::Qqvga => 160,
            Self::Qvga => 320,
            Self::Vga => 640,
            Self::Svga => 800,
            Self::Uxga => 1600,
        }
    }

    /// Output height in pixels.
    pub const fn height(self) -> u16 {
        match self {
            Self::Qqvga => 120,
            Self::Qvga => 240,
            Self::Vga => 480,
            Self::Svga => 600,
            Self::Uxga => 1200,
        }
    }

    /// Sensor front-end readout mode table (`CIF`, `SVGA`, or `UXGA`).
    pub const fn sensor_mode_regs(self) -> &'static [RegVal] {
        match self {
            Self::Qqvga | Self::Qvga => SENSOR_CIF_REGS,
            Self::Vga | Self::Svga => SENSOR_SVGA_REGS,
            Self::Uxga => SENSOR_UXGA_REGS,
        }
    }

    /// Nominal sensor front-end vertical timing metadata for this frame size (standard 24 MHz
    /// XVCLK with `CLKRC = 0x01`, OV2640 Datasheet Rev. 2.2).
    pub const fn timing(self) -> FrameTiming {
        match self {
            Self::Qqvga | Self::Qvga => FrameTiming {
                vts: 336,
                line_time_100ns: 496, // 336 * 49.6 us = 16.666 ms (~60.0 fps)
                nominal_fps_x10: 600,
            },
            Self::Vga | Self::Svga => FrameTiming {
                vts: 672,
                line_time_100ns: 496, // 672 * 49.6 us = 33.331 ms (~30.0 fps)
                nominal_fps_x10: 300,
            },
            Self::Uxga => FrameTiming {
                vts: 1_248,
                line_time_100ns: 534, // 1248 * 53.4 us = 66.643 ms (~15.0 fps)
                nominal_fps_x10: 150,
            },
        }
    }

    /// Pure-integer nominal frame period in microseconds for this frame size.
    pub const fn frame_period_us(self) -> u32 {
        self.timing().frame_period_us()
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside this frame size's
    /// frame period minus `vblank_guard_us` and the `VTS - EXPOSURE_MARGIN` hardware margin.
    pub const fn budget_capped_exposure_lines(self, desired_us: u32, vblank_guard_us: u32) -> u16 {
        self.timing()
            .budget_capped_exposure_lines(desired_us, vblank_guard_us)
    }

    /// Maximum safe exposure in microseconds that fits within this frame size's frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(self, vblank_guard_us: u32) -> u32 {
        self.timing().max_exposure_us(vblank_guard_us)
    }
}

/// Pure-integer sensor front-end vertical timing metadata for an OV2640 [`FrameSize`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameTiming {
    /// Default total vertical lines per frame (`VTS`).
    pub vts: u16,
    /// Line period in tenths of a microsecond (`100 ns` units) for zero-float `u32` math.
    pub line_time_100ns: u32,
    /// Nominal frame rate in tenths of a hertz (`600` = `60.0 fps`).
    pub nominal_fps_x10: u32,
}

impl FrameTiming {
    /// Converts `exposure_us` microseconds into whole sensor lines clamped to
    /// `[EXPOSURE_MIN, EXPOSURE_MAX]`.
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        if self.line_time_100ns == 0 {
            return EXPOSURE_MIN;
        }
        let clamped_us = if exposure_us > 1_000_000 {
            1_000_000
        } else {
            exposure_us
        };
        let num = clamped_us * 10 + (self.line_time_100ns / 2);
        let lines = num / self.line_time_100ns;
        if lines < EXPOSURE_MIN as u32 {
            EXPOSURE_MIN
        } else if lines > EXPOSURE_MAX as u32 {
            EXPOSURE_MAX
        } else {
            lines as u16
        }
    }

    /// Converts whole sensor `lines` into exposure time in microseconds.
    pub const fn lines_to_exposure_us(self, lines: u16) -> u32 {
        ((lines as u32) * self.line_time_100ns + 5) / 10
    }

    /// Pure-integer frame period in microseconds (`VTS` lines).
    pub const fn frame_period_us(self) -> u32 {
        self.lines_to_exposure_us(self.vts)
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the frame period
    /// minus `vblank_guard_us` and the OV2640 `VTS - EXPOSURE_MARGIN` hardware margin.
    pub const fn budget_capped_exposure_lines(self, desired_us: u32, vblank_guard_us: u32) -> u16 {
        let hw_sub = self.vts.saturating_sub(EXPOSURE_MARGIN);
        let hw_max = if hw_sub < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            hw_sub
        };
        let frame_us = self.frame_period_us();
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
        if lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            lines
        }
    }

    /// Maximum safe exposure in microseconds that fits within the frame period minus
    /// `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(self, vblank_guard_us: u32) -> u32 {
        let lines = self.budget_capped_exposure_lines(u32::MAX, vblank_guard_us);
        self.lines_to_exposure_us(lines)
    }
}

const _: () = {
    let qqvga = FrameSize::Qqvga;
    let qvga = FrameSize::Qvga;
    let vga = FrameSize::Vga;
    let svga = FrameSize::Svga;
    let uxga = FrameSize::Uxga;
    assert!(qqvga.frame_period_us() > 16_000);
    assert!(qqvga.max_exposure_us(500) <= qqvga.frame_period_us() - 500);
    assert!(qvga.frame_period_us() > 16_000);
    assert!(qvga.max_exposure_us(500) <= qvga.frame_period_us() - 500);
    assert!(qvga.budget_capped_exposure_lines(u32::MAX, 0) <= qvga.timing().vts - EXPOSURE_MARGIN);
    assert!(vga.frame_period_us() > 33_000);
    assert!(vga.max_exposure_us(500) <= vga.frame_period_us() - 500);
    assert!(svga.frame_period_us() > 33_000);
    assert!(svga.max_exposure_us(500) <= svga.frame_period_us() - 500);
    assert!(uxga.frame_period_us() > 66_000);
    assert!(uxga.max_exposure_us(500) <= uxga.frame_period_us() - 500);
    assert!(uxga.budget_capped_exposure_lines(u32::MAX, 0) <= uxga.timing().vts - EXPOSURE_MARGIN);
};

/// Supported OV2640 DVP output pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PixelFormat {
    /// 16-bit `RGB565` (2 bytes/pixel).
    #[default]
    Rgb565,
    /// 16-bit `YUV422` (`YUYV`, 2 bytes/pixel).
    Yuv422,
    /// Hardware-compressed `JPEG` bitstream (quality via [`Ov2640::set_jpeg_quality`]).
    Jpeg,
    /// Monochrome grayscale via `YUV422` + DSP Special Digital Effects B&W mode (`U = V = 0x80`).
    Grayscale,
}

/// Exposure & gain control policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ExposureMode {
    /// Hardware automatic exposure & gain (`COM8` AEC + AGC enabled).
    #[default]
    Auto,
    /// Manual 16-bit exposure (`0..=65535`) and 8-bit gain (`0..=255`).
    Manual { exposure: u16, gain: u8 },
}

/// Initialization parameters for [`Ov2640::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraConfig {
    /// Output resolution (`QQVGA..=UXGA`).
    pub frame_size: FrameSize,
    /// Output pixel format (`RGB565`, `YUV422`, `JPEG`, `Grayscale`).
    pub pixel_format: PixelFormat,
    /// JPEG quantization scale (`4..=63`, applied when `pixel_format == PixelFormat::Jpeg`).
    pub jpeg_quality: u8,
    /// Auto or manual exposure/gain mode.
    pub exposure: ExposureMode,
    /// Horizontal mirror (`REG04` bit 7).
    pub hflip: bool,
    /// Vertical flip (`REG04` bit 6).
    pub vflip: bool,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            frame_size: FrameSize::Qvga,
            pixel_format: PixelFormat::Rgb565,
            jpeg_quality: JPEG_QUALITY_DEFAULT,
            exposure: ExposureMode::Auto,
            hflip: false,
            vflip: false,
        }
    }
}

/// Sensor CIF (`400x296`) base register table transcribed from `espressif/esp32-camera`
/// `ov2640_settings.h` (`ov2640_settings_cif`, used for QQVGA / QVGA).
pub const SENSOR_CIF_REGS: &[RegVal] = &[
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::R_BYPASS, 0x01),
    RegVal::new(reg::dsp::RESET, 0x04),
    RegVal::new(REG_BANK_SEL, Bank::Sensor as u8),
    RegVal::new(reg::sensor::CLKRC, 0x01),
    RegVal::new(reg::sensor::COM7, reg::sensor::COM7_RES_CIF),
    RegVal::new(reg::sensor::HSTART, 0x11),
    RegVal::new(reg::sensor::HSTOP, 0x43),
    RegVal::new(reg::sensor::VSTART, 0x00),
    RegVal::new(reg::sensor::VSTOP, 0x25),
    RegVal::new(reg::sensor::REG32, 0x89),
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::HSIZE8, 0x32), // 400 / 8
    RegVal::new(reg::dsp::VSIZE8, 0x25), // 296 / 8
    RegVal::new(reg::dsp::SIZEL, 0x00),
    RegVal::new(reg::dsp::HSIZE, 0x64), // 400 / 4
    RegVal::new(reg::dsp::VSIZE, 0x4A), // 296 / 4
    RegVal::new(reg::dsp::XOFFL, 0x00),
    RegVal::new(reg::dsp::YOFFL, 0x00),
    RegVal::new(reg::dsp::VHYX, 0x00),
    RegVal::new(reg::dsp::TEST, 0x00),
    RegVal::new(reg::dsp::CTRLI, 0x00),
    RegVal::new(reg::dsp::R_DVP_SP, 0x82),
    RegVal::new(reg::dsp::R_BYPASS, 0x00),
];

/// Sensor SVGA (`800x600`) base register table transcribed from `espressif/esp32-camera`
/// `ov2640_settings.h` (`ov2640_settings_svga`, used for VGA / SVGA).
pub const SENSOR_SVGA_REGS: &[RegVal] = &[
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::R_BYPASS, 0x01),
    RegVal::new(reg::dsp::RESET, 0x04),
    RegVal::new(REG_BANK_SEL, Bank::Sensor as u8),
    RegVal::new(reg::sensor::CLKRC, 0x01),
    RegVal::new(reg::sensor::COM7, reg::sensor::COM7_RES_SVGA),
    RegVal::new(reg::sensor::HSTART, 0x11),
    RegVal::new(reg::sensor::HSTOP, 0x43),
    RegVal::new(reg::sensor::VSTART, 0x00),
    RegVal::new(reg::sensor::VSTOP, 0x4B),
    RegVal::new(reg::sensor::REG32, 0x09),
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::HSIZE8, 0x64), // 800 / 8
    RegVal::new(reg::dsp::VSIZE8, 0x4B), // 600 / 8
    RegVal::new(reg::dsp::SIZEL, 0x00),
    RegVal::new(reg::dsp::HSIZE, 0xC8), // 800 / 4
    RegVal::new(reg::dsp::VSIZE, 0x96), // 600 / 4
    RegVal::new(reg::dsp::XOFFL, 0x00),
    RegVal::new(reg::dsp::YOFFL, 0x00),
    RegVal::new(reg::dsp::VHYX, 0x00),
    RegVal::new(reg::dsp::TEST, 0x00),
    RegVal::new(reg::dsp::CTRLI, 0x00),
    RegVal::new(reg::dsp::R_DVP_SP, 0x82),
    RegVal::new(reg::dsp::R_BYPASS, 0x00),
];

/// Sensor UXGA (`1600x1200`) base register table transcribed from `espressif/esp32-camera`
/// `ov2640_settings.h` (`ov2640_settings_uxga`).
pub const SENSOR_UXGA_REGS: &[RegVal] = &[
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::R_BYPASS, 0x01),
    RegVal::new(reg::dsp::RESET, 0x04),
    RegVal::new(REG_BANK_SEL, Bank::Sensor as u8),
    RegVal::new(reg::sensor::CLKRC, 0x01),
    RegVal::new(reg::sensor::COM7, reg::sensor::COM7_RES_UXGA),
    RegVal::new(reg::sensor::HSTART, 0x11),
    RegVal::new(reg::sensor::HSTOP, 0x75),
    RegVal::new(reg::sensor::VSTART, 0x01),
    RegVal::new(reg::sensor::VSTOP, 0x97),
    RegVal::new(reg::sensor::REG32, 0x36),
    RegVal::new(REG_BANK_SEL, Bank::Dsp as u8),
    RegVal::new(reg::dsp::HSIZE8, 0xC8), // 1600 / 8
    RegVal::new(reg::dsp::VSIZE8, 0x96), // 1200 / 8
    RegVal::new(reg::dsp::SIZEL, 0x00),
    RegVal::new(reg::dsp::HSIZE, 0x90), // 1600 / 4 = 0x190
    RegVal::new(reg::dsp::VSIZE, 0x2C), // 1200 / 4 = 0x12C
    RegVal::new(reg::dsp::XOFFL, 0x00),
    RegVal::new(reg::dsp::YOFFL, 0x00),
    RegVal::new(reg::dsp::VHYX, 0x88),
    RegVal::new(reg::dsp::TEST, 0x00),
    RegVal::new(reg::dsp::CTRLI, 0x00),
    RegVal::new(reg::dsp::R_DVP_SP, 0x82),
    RegVal::new(reg::dsp::R_BYPASS, 0x00),
];

/// Encodes DSP output dimensions `(width, height)` into `(ZMOW, ZMOH, ZMHH)`.
///
/// Validates `width` in `4..=1600`, `height` in `4..=1200`, and both divisible by 4.
pub const fn encode_output_size(width: u16, height: u16) -> Result<(u8, u8, u8)> {
    if width < 4
        || width > 1600
        || height < 4
        || height > 1200
        || (width & 3) != 0
        || (height & 3) != 0
    {
        return Err(Status::INVALID_ARGUMENT);
    }
    let outw = width >> 2;
    let outh = height >> 2;
    let zmow = (outw & 0xFF) as u8;
    let zmoh = (outh & 0xFF) as u8;
    let zmhh = ((((outh >> 8) & 0x01) << 2) | ((outw >> 8) & 0x03)) as u8;
    Ok((zmow, zmoh, zmhh))
}

/// Packs a 16-bit OV2640 manual exposure count into `(reg45_low6, aec_mid8, com1_low2)` matching
/// `REG45[5:0] | AEC[7:0] | COM1[1:0]`.
pub const fn pack_exposure(exposure: u16) -> (u8, u8, u8) {
    let com1 = (exposure & 0x03) as u8;
    let aec = ((exposure >> 2) & 0xFF) as u8;
    let reg45 = ((exposure >> 10) & 0x3F) as u8;
    (reg45, aec, com1)
}

/// Unpacks `(reg45_low6, aec_mid8, com1_low2)` back into a 16-bit exposure count.
pub const fn unpack_exposure(reg45: u8, aec: u8, com1: u8) -> u16 {
    (((reg45 & 0x3F) as u16) << 10) | ((aec as u16) << 2) | ((com1 & 0x03) as u16)
}

/// Generic OmniVision OV2640 2 MP DVP camera driver over dual-bank I2C / SCCB.
#[derive(Debug)]
pub struct Ov2640<I> {
    bus: I,
    address: u8,
    active_bank: Option<Bank>,
    config: CameraConfig,
    test_pattern: bool,
}

impl<I> Ov2640<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            active_bank: None,
            config: CameraConfig::default(),
            test_pattern: false,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x30`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            active_bank: None,
            config: CameraConfig {
                frame_size: FrameSize::Qvga,
                pixel_format: PixelFormat::Rgb565,
                jpeg_quality: JPEG_QUALITY_DEFAULT,
                exposure: ExposureMode::Auto,
                hflip: false,
                vflip: false,
            },
            test_pattern: false,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached [`CameraConfig`].
    pub const fn config(&self) -> CameraConfig {
        self.config
    }

    /// Returns whether the color-bar test pattern is currently enabled.
    pub const fn test_pattern_enabled(&self) -> bool {
        self.test_pattern
    }

    /// Returns the nominal frame period in microseconds for the active [`FrameSize`].
    pub const fn frame_period_us(&self) -> u32 {
        self.config.frame_size.frame_period_us()
    }

    /// Returns the maximum safe exposure in microseconds that fits within the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.config.frame_size.max_exposure_us(vblank_guard_us)
    }

    const fn active_manual_gain(&self) -> u8 {
        match self.config.exposure {
            ExposureMode::Manual { gain, .. } => gain,
            ExposureMode::Auto => 0,
        }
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
}

impl<I: I2c> Ov2640<I> {
    /// Selects register bank (`0xFF`) only if different from the cached bank.
    pub fn select_bank(&mut self, bank: Bank) -> Result<()> {
        if self.active_bank == Some(bank) {
            return Ok(());
        }
        self.bus
            .write(self.address, &[REG_BANK_SEL, bank as u8])
            .map_err(i2c_status)?;
        self.active_bank = Some(bank);
        Ok(())
    }

    /// Reads the 16-bit product ID (`PID << 8 | VER`) from Sensor bank `0x0A`/`0x0B`.
    pub fn chip_id(&mut self) -> Result<u16> {
        let pid = self.read_reg(Bank::Sensor, reg::sensor::PID)?;
        let ver = self.read_reg(Bank::Sensor, reg::sensor::VER)?;
        Ok(u16::from_be_bytes([pid, ver]))
    }

    /// Reads the 16-bit manufacturer ID (`MIDH << 8 | MIDL`, expected `0x7FA2`).
    pub fn manufacturer_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(Bank::Sensor, reg::sensor::MIDH)?;
        let lo = self.read_reg(Bank::Sensor, reg::sensor::MIDL)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Probes `PID == 0x26` and `VER` in `{0x41, 0x42}`, returning `Status::NO_DEVICE` on mismatch.
    pub fn probe(&mut self) -> Result<u16> {
        let id = self.chip_id()?;
        let pid = (id >> 8) as u8;
        let ver = (id & 0xFF) as u8;
        if pid != PID_VALUE || (ver != VER_REV_A && ver != VER_REV_B) {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Issues a software reset (`COM7 = 0x80` in Sensor bank) and waits 10 ms.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.active_bank = None;
        self.write_reg(Bank::Sensor, reg::sensor::COM7, reg::sensor::COM7_SRST)?;
        self.active_bank = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes the sensor, soft-resets, configures frame size, pixel format, JPEG quality, exposure,
    /// and flips.
    pub fn init<D: DelayNs>(&mut self, config: CameraConfig, delay: &mut D) -> Result<()> {
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&config.jpeg_quality) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe()?;
        self.soft_reset(delay)?;
        self.set_frame_size(config.frame_size)?;
        self.set_pixel_format(config.pixel_format)?;
        if config.pixel_format == PixelFormat::Jpeg {
            self.set_jpeg_quality(config.jpeg_quality)?;
        }
        self.set_exposure_mode(config.exposure)?;
        self.set_flips(config.hflip, config.vflip)?;
        self.config = config;
        self.test_pattern = false;
        Ok(())
    }

    /// Replays a bank-switched register table verbatim (tracks `0xFF` bank switches automatically).
    pub fn write_table(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.bus
                .write(self.address, &[entry.reg, entry.val])
                .map_err(i2c_status)?;
            if entry.reg == REG_BANK_SEL {
                self.active_bank = match entry.val {
                    0x00 => Some(Bank::Dsp),
                    0x01 => Some(Bank::Sensor),
                    _ => None,
                };
            }
        }
        Ok(())
    }

    /// Switches output resolution (`QQVGA`, `QVGA`, `VGA`, `SVGA`, `UXGA`) by programming the
    /// matching sensor readout window and DSP zoom output registers (`ZMOW`/`ZMOH`/`ZMHH`).
    pub fn set_frame_size(&mut self, size: FrameSize) -> Result<()> {
        self.write_table(size.sensor_mode_regs())?;
        let (zmow, zmoh, zmhh) = encode_output_size(size.width(), size.height())?;
        self.write_reg(Bank::Dsp, reg::dsp::ZMOW, zmow)?;
        self.write_reg(Bank::Dsp, reg::dsp::ZMOH, zmoh)?;
        self.write_reg(Bank::Dsp, reg::dsp::ZMHH, zmhh)?;
        self.write_reg(Bank::Dsp, reg::dsp::RESET, 0x00)?;
        self.config.frame_size = size;
        Ok(())
    }

    /// Configures output pixel format (`RGB565`, `YUV422`, `JPEG`, or `Grayscale`).
    pub fn set_pixel_format(&mut self, format: PixelFormat) -> Result<()> {
        let mode = match format {
            PixelFormat::Rgb565 => reg::dsp::IMAGE_MODE_RGB565,
            PixelFormat::Yuv422 | PixelFormat::Grayscale => reg::dsp::IMAGE_MODE_YUV422,
            PixelFormat::Jpeg => reg::dsp::IMAGE_MODE_JPEG,
        };
        self.write_reg(Bank::Dsp, reg::dsp::IMAGE_MODE, mode)?;

        let mut ctrl2 = self.read_reg(Bank::Dsp, reg::dsp::CTRL2)?;
        if format == PixelFormat::Grayscale {
            ctrl2 |= reg::dsp::CTRL2_SDE_EN;
            self.write_reg(Bank::Dsp, reg::dsp::CTRL2, ctrl2)?;
            // SDE B&W mode: fixed U = 0x80, V = 0x80 (OV2640 DS / esp32-camera).
            self.write_reg(Bank::Dsp, reg::dsp::BPADDR, 0x00)?;
            self.write_reg(Bank::Dsp, reg::dsp::BPDATA, 0x18)?;
            self.write_reg(Bank::Dsp, reg::dsp::BPADDR, 0x05)?;
            self.write_reg(Bank::Dsp, reg::dsp::BPDATA, 0x80)?;
            self.write_reg(Bank::Dsp, reg::dsp::BPDATA, 0x80)?;
        } else {
            ctrl2 &= !reg::dsp::CTRL2_SDE_EN;
            self.write_reg(Bank::Dsp, reg::dsp::CTRL2, ctrl2)?;
        }
        self.config.pixel_format = format;
        Ok(())
    }

    /// Sets JPEG quantization scale (`4..=63`; lower = higher visual quality).
    pub fn set_jpeg_quality(&mut self, quality: u8) -> Result<()> {
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&quality) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(Bank::Dsp, reg::dsp::QS, quality)?;
        self.config.jpeg_quality = quality;
        Ok(())
    }

    /// Configures automatic or manual exposure & gain (`COM8`, `REG45`, `AEC`, `COM1`, `GAIN`).
    pub fn set_exposure_mode(&mut self, mode: ExposureMode) -> Result<()> {
        let mut com8 = self.read_reg(Bank::Sensor, reg::sensor::COM8)?;
        match mode {
            ExposureMode::Auto => {
                com8 |= reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN;
                self.write_reg(Bank::Sensor, reg::sensor::COM8, com8)?;
            }
            ExposureMode::Manual { exposure, gain } => {
                com8 &= !(reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN);
                self.write_reg(Bank::Sensor, reg::sensor::COM8, com8)?;
                let (r45, aec, com1_lo) = pack_exposure(exposure);
                let mut reg45 = self.read_reg(Bank::Sensor, reg::sensor::REG45)?;
                reg45 = (reg45 & !0x3F) | r45;
                let mut com1 = self.read_reg(Bank::Sensor, reg::sensor::COM1)?;
                com1 = (com1 & !0x03) | com1_lo;
                self.write_reg(Bank::Sensor, reg::sensor::REG45, reg45)?;
                self.write_reg(Bank::Sensor, reg::sensor::AEC, aec)?;
                self.write_reg(Bank::Sensor, reg::sensor::COM1, com1)?;
                self.write_reg(Bank::Sensor, reg::sensor::GAIN, gain)?;
            }
        }
        self.config.exposure = mode;
        Ok(())
    }

    /// Sets manual exposure in microseconds, strictly capped to fit inside the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin, preserving the
    /// active manual gain (or `0` when switching from [`ExposureMode::Auto`]) and returning whole
    /// lines written.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .config
            .frame_size
            .budget_capped_exposure_lines(desired_us, vblank_guard_us);
        let gain = self.active_manual_gain();
        self.set_exposure_mode(ExposureMode::Manual {
            exposure: lines,
            gain,
        })?;
        Ok(lines)
    }

    /// Configures horizontal mirror and vertical flip (`REG04` bits 7 and 6).
    pub fn set_flips(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let mut reg04 = self.read_reg(Bank::Sensor, reg::sensor::REG04)?;
        if hflip {
            reg04 |= reg::sensor::REG04_HFLIP;
        } else {
            reg04 &= !reg::sensor::REG04_HFLIP;
        }
        if vflip {
            reg04 |= reg::sensor::REG04_VFLIP;
        } else {
            reg04 &= !reg::sensor::REG04_VFLIP;
        }
        self.write_reg(Bank::Sensor, reg::sensor::REG04, reg04)?;
        self.config.hflip = hflip;
        self.config.vflip = vflip;
        Ok(())
    }

    /// Enables or disables the built-in color-bar test pattern (`COM7` bit 1).
    pub fn set_test_pattern(&mut self, enable: bool) -> Result<()> {
        let mut com7 = self.read_reg(Bank::Sensor, reg::sensor::COM7)?;
        if enable {
            com7 |= reg::sensor::COM7_COLOR_BAR;
        } else {
            com7 &= !reg::sensor::COM7_COLOR_BAR;
        }
        self.write_reg(Bank::Sensor, reg::sensor::COM7, com7)?;
        self.test_pattern = enable;
        Ok(())
    }

    /// Places the sensor into (`true`) or wakes it from (`false`) software standby (`COM2` bit 4).
    pub fn set_standby(&mut self, standby: bool) -> Result<()> {
        let mut com2 = self.read_reg(Bank::Sensor, reg::sensor::COM2)?;
        if standby {
            com2 |= reg::sensor::COM2_STANDBY;
        } else {
            com2 &= !reg::sensor::COM2_STANDBY;
        }
        self.write_reg(Bank::Sensor, reg::sensor::COM2, com2)
    }

    /// Reads one 8-bit register from `bank`.
    pub fn read_reg(&mut self, bank: Bank, register: u8) -> Result<u8> {
        self.select_bank(bank)?;
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit `value` to `register` in `bank`.
    pub fn write_reg(&mut self, bank: Bank, register: u8, value: u8) -> Result<()> {
        self.select_bank(bank)?;
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ov2640<I> {
    /// Async twin of [`select_bank`](Self::select_bank).
    pub async fn select_bank_async(&mut self, bank: Bank) -> Result<()> {
        if self.active_bank == Some(bank) {
            return Ok(());
        }
        self.bus
            .write(self.address, &[REG_BANK_SEL, bank as u8])
            .await
            .map_err(i2c_status)?;
        self.active_bank = Some(bank);
        Ok(())
    }

    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let pid = self.read_reg_async(Bank::Sensor, reg::sensor::PID).await?;
        let ver = self.read_reg_async(Bank::Sensor, reg::sensor::VER).await?;
        Ok(u16::from_be_bytes([pid, ver]))
    }

    /// Async twin of [`manufacturer_id`](Self::manufacturer_id).
    pub async fn manufacturer_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(Bank::Sensor, reg::sensor::MIDH).await?;
        let lo = self.read_reg_async(Bank::Sensor, reg::sensor::MIDL).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = self.chip_id_async().await?;
        let pid = (id >> 8) as u8;
        let ver = (id & 0xFF) as u8;
        if pid != PID_VALUE || (ver != VER_REV_A && ver != VER_REV_B) {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.active_bank = None;
        self.write_reg_async(Bank::Sensor, reg::sensor::COM7, reg::sensor::COM7_SRST)
            .await?;
        self.active_bank = None;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        config: CameraConfig,
        delay: &mut D,
    ) -> Result<()> {
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&config.jpeg_quality) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.set_frame_size_async(config.frame_size).await?;
        self.set_pixel_format_async(config.pixel_format).await?;
        if config.pixel_format == PixelFormat::Jpeg {
            self.set_jpeg_quality_async(config.jpeg_quality).await?;
        }
        self.set_exposure_mode_async(config.exposure).await?;
        self.set_flips_async(config.hflip, config.vflip).await?;
        self.config = config;
        self.test_pattern = false;
        Ok(())
    }

    /// Async twin of [`write_table`](Self::write_table).
    pub async fn write_table_async(&mut self, table: &[RegVal]) -> Result<()> {
        for entry in table {
            self.bus
                .write(self.address, &[entry.reg, entry.val])
                .await
                .map_err(i2c_status)?;
            if entry.reg == REG_BANK_SEL {
                self.active_bank = match entry.val {
                    0x00 => Some(Bank::Dsp),
                    0x01 => Some(Bank::Sensor),
                    _ => None,
                };
            }
        }
        Ok(())
    }

    /// Async twin of [`set_frame_size`](Self::set_frame_size).
    pub async fn set_frame_size_async(&mut self, size: FrameSize) -> Result<()> {
        self.write_table_async(size.sensor_mode_regs()).await?;
        let (zmow, zmoh, zmhh) = encode_output_size(size.width(), size.height())?;
        self.write_reg_async(Bank::Dsp, reg::dsp::ZMOW, zmow)
            .await?;
        self.write_reg_async(Bank::Dsp, reg::dsp::ZMOH, zmoh)
            .await?;
        self.write_reg_async(Bank::Dsp, reg::dsp::ZMHH, zmhh)
            .await?;
        self.write_reg_async(Bank::Dsp, reg::dsp::RESET, 0x00)
            .await?;
        self.config.frame_size = size;
        Ok(())
    }

    /// Async twin of [`set_pixel_format`](Self::set_pixel_format).
    pub async fn set_pixel_format_async(&mut self, format: PixelFormat) -> Result<()> {
        let mode = match format {
            PixelFormat::Rgb565 => reg::dsp::IMAGE_MODE_RGB565,
            PixelFormat::Yuv422 | PixelFormat::Grayscale => reg::dsp::IMAGE_MODE_YUV422,
            PixelFormat::Jpeg => reg::dsp::IMAGE_MODE_JPEG,
        };
        self.write_reg_async(Bank::Dsp, reg::dsp::IMAGE_MODE, mode)
            .await?;

        let mut ctrl2 = self.read_reg_async(Bank::Dsp, reg::dsp::CTRL2).await?;
        if format == PixelFormat::Grayscale {
            ctrl2 |= reg::dsp::CTRL2_SDE_EN;
            self.write_reg_async(Bank::Dsp, reg::dsp::CTRL2, ctrl2)
                .await?;
            self.write_reg_async(Bank::Dsp, reg::dsp::BPADDR, 0x00)
                .await?;
            self.write_reg_async(Bank::Dsp, reg::dsp::BPDATA, 0x18)
                .await?;
            self.write_reg_async(Bank::Dsp, reg::dsp::BPADDR, 0x05)
                .await?;
            self.write_reg_async(Bank::Dsp, reg::dsp::BPDATA, 0x80)
                .await?;
            self.write_reg_async(Bank::Dsp, reg::dsp::BPDATA, 0x80)
                .await?;
        } else {
            ctrl2 &= !reg::dsp::CTRL2_SDE_EN;
            self.write_reg_async(Bank::Dsp, reg::dsp::CTRL2, ctrl2)
                .await?;
        }
        self.config.pixel_format = format;
        Ok(())
    }

    /// Async twin of [`set_jpeg_quality`](Self::set_jpeg_quality).
    pub async fn set_jpeg_quality_async(&mut self, quality: u8) -> Result<()> {
        if !(JPEG_QUALITY_MIN..=JPEG_QUALITY_MAX).contains(&quality) {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(Bank::Dsp, reg::dsp::QS, quality)
            .await?;
        self.config.jpeg_quality = quality;
        Ok(())
    }

    /// Async twin of [`set_exposure_mode`](Self::set_exposure_mode).
    pub async fn set_exposure_mode_async(&mut self, mode: ExposureMode) -> Result<()> {
        let mut com8 = self.read_reg_async(Bank::Sensor, reg::sensor::COM8).await?;
        match mode {
            ExposureMode::Auto => {
                com8 |= reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN;
                self.write_reg_async(Bank::Sensor, reg::sensor::COM8, com8)
                    .await?;
            }
            ExposureMode::Manual { exposure, gain } => {
                com8 &= !(reg::sensor::COM8_AEC_EN | reg::sensor::COM8_AGC_EN);
                self.write_reg_async(Bank::Sensor, reg::sensor::COM8, com8)
                    .await?;
                let (r45, aec, com1_lo) = pack_exposure(exposure);
                let mut reg45 = self
                    .read_reg_async(Bank::Sensor, reg::sensor::REG45)
                    .await?;
                reg45 = (reg45 & !0x3F) | r45;
                let mut com1 = self.read_reg_async(Bank::Sensor, reg::sensor::COM1).await?;
                com1 = (com1 & !0x03) | com1_lo;
                self.write_reg_async(Bank::Sensor, reg::sensor::REG45, reg45)
                    .await?;
                self.write_reg_async(Bank::Sensor, reg::sensor::AEC, aec)
                    .await?;
                self.write_reg_async(Bank::Sensor, reg::sensor::COM1, com1)
                    .await?;
                self.write_reg_async(Bank::Sensor, reg::sensor::GAIN, gain)
                    .await?;
            }
        }
        self.config.exposure = mode;
        Ok(())
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines = self
            .config
            .frame_size
            .budget_capped_exposure_lines(desired_us, vblank_guard_us);
        let gain = self.active_manual_gain();
        self.set_exposure_mode_async(ExposureMode::Manual {
            exposure: lines,
            gain,
        })
        .await?;
        Ok(lines)
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let mut reg04 = self
            .read_reg_async(Bank::Sensor, reg::sensor::REG04)
            .await?;
        if hflip {
            reg04 |= reg::sensor::REG04_HFLIP;
        } else {
            reg04 &= !reg::sensor::REG04_HFLIP;
        }
        if vflip {
            reg04 |= reg::sensor::REG04_VFLIP;
        } else {
            reg04 &= !reg::sensor::REG04_VFLIP;
        }
        self.write_reg_async(Bank::Sensor, reg::sensor::REG04, reg04)
            .await?;
        self.config.hflip = hflip;
        self.config.vflip = vflip;
        Ok(())
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, enable: bool) -> Result<()> {
        let mut com7 = self.read_reg_async(Bank::Sensor, reg::sensor::COM7).await?;
        if enable {
            com7 |= reg::sensor::COM7_COLOR_BAR;
        } else {
            com7 &= !reg::sensor::COM7_COLOR_BAR;
        }
        self.write_reg_async(Bank::Sensor, reg::sensor::COM7, com7)
            .await?;
        self.test_pattern = enable;
        Ok(())
    }

    /// Async twin of [`set_standby`](Self::set_standby).
    pub async fn set_standby_async(&mut self, standby: bool) -> Result<()> {
        let mut com2 = self.read_reg_async(Bank::Sensor, reg::sensor::COM2).await?;
        if standby {
            com2 |= reg::sensor::COM2_STANDBY;
        } else {
            com2 &= !reg::sensor::COM2_STANDBY;
        }
        self.write_reg_async(Bank::Sensor, reg::sensor::COM2, com2)
            .await
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, bank: Bank, register: u8) -> Result<u8> {
        self.select_bank_async(bank).await?;
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut buf)
            .await
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, bank: Bank, register: u8, value: u8) -> Result<()> {
        self.select_bank_async(bank).await?;
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

impl<I: I2c> BudgetCappedExposure for Ov2640<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2640::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2640::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2640::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov2640<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Ov2640::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Ov2640::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov2640::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_size_and_exposure_encoding_match_datasheet() {
        assert_eq!(encode_output_size(160, 120), Ok((0x28, 0x1E, 0x00)));
        assert_eq!(encode_output_size(320, 240), Ok((0x50, 0x3C, 0x00)));
        assert_eq!(encode_output_size(640, 480), Ok((0xA0, 0x78, 0x00)));
        assert_eq!(encode_output_size(800, 600), Ok((0xC8, 0x96, 0x00)));
        assert_eq!(encode_output_size(1600, 1200), Ok((0x90, 0x2C, 0x05)));
        assert_eq!(
            encode_output_size(1601, 1200),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(encode_output_size(322, 240), Err(Status::INVALID_ARGUMENT));

        let (r45, aec, com1) = pack_exposure(0x1234);
        assert_eq!(unpack_exposure(r45, aec, com1), 0x1234);
        let (r45_max, aec_max, com1_max) = pack_exposure(EXPOSURE_MAX);
        assert_eq!(unpack_exposure(r45_max, aec_max, com1_max), EXPOSURE_MAX);
    }

    #[test]
    fn budget_capped_exposure_respects_guard_and_hw_margin() {
        for size in [
            FrameSize::Qqvga,
            FrameSize::Qvga,
            FrameSize::Vga,
            FrameSize::Svga,
            FrameSize::Uxga,
        ] {
            let timing = size.timing();
            let frame_us = size.frame_period_us();
            assert!(frame_us > 16_000);

            let max_us = size.max_exposure_us(500);
            assert!(max_us <= frame_us - 500);
            assert!(max_us >= frame_us - 600);

            let lines_no_guard = size.budget_capped_exposure_lines(u32::MAX, 0);
            assert_eq!(lines_no_guard, timing.vts - EXPOSURE_MARGIN);

            let lines_guarded = size.budget_capped_exposure_lines(u32::MAX, 1_000);
            assert!(timing.lines_to_exposure_us(lines_guarded) <= frame_us - 1_000);

            assert_eq!(
                size.budget_capped_exposure_lines(5_000, frame_us + 200),
                EXPOSURE_MIN
            );
            let small = size.budget_capped_exposure_lines(5_000, 500);
            assert_eq!(small, timing.exposure_us_to_lines(5_000));
        }
    }
}
