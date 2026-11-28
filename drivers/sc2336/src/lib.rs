//! Generic, board-agnostic SmartSens SC2336 2 MP (1080p) 2-lane MIPI-CSI CMOS image sensor
//! driver over I2C / SCCB (16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the sensor's SCCB / I2C control registers. MIPI-CSI receiver
//! setup, `XCLK` generation, reset/power-down GPIOs, and DMA frame capture belong to the board
//! crate.
//!
//! Register addresses, default 7-bit I2C address (`0x30`), product ID (`0x3107`/`0x3108` =
//! `0xCB3A`), mode select (`0x0100`), soft reset (`0x0103`), window/HTS/VTS registers
//! (`0x3208..=0x320F`), mirror/flip control (`0x3221`: `0x06` mirror, `0x60` flip), group hold
//! (`0x3812`), 3-byte half-line exposure packing (`0x3E00..=0x3E02`), analog/digital gain
//! registers (`0x3E09` / `0x3E06` / `0x3E07`), and test-pattern control (`0x4501`) are
//! transcribed from the open-source `espressif/esp-video-components`
//! `esp_cam_sensor/sensors/sc2336/sc2336.c` & `sc2336_settings.h`, Linux `drivers/media/i2c/sc2336.c`,
//! and the SmartSens SC2336 datasheet.
//!
//! For full hardware bring-up on a specific oscillator/PHY rate, pass the glass/XCLK register
//! table from `sc2336_settings.h` via [`Sc2336::init_with_table`]; [`Sc2336::configure_mode`]
//! applies the portable window/timing/control register subset directly.

#![no_std]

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

/// Default 7-bit I2C / SCCB address of the SmartSens SC2336 (`0x30`).
pub const DEFAULT_ADDRESS: u8 = 0x30;
/// Alternate 7-bit I2C / SCCB address when `SID` is pulled high (`0x32`).
pub const ALT_ADDRESS: u8 = 0x32;

/// Expected 16-bit product ID (`CHIP_ID_HI` `0x3107` = `0xCB`, `CHIP_ID_LO` `0x3108` = `0x3A`).
pub const CHIP_ID: u16 = 0xCB3A;

/// Active sensor array width in pixels (1920).
pub const ACTIVE_WIDTH: u16 = 1920;
/// Active sensor array height in pixels (1080).
pub const ACTIVE_HEIGHT: u16 = 1080;

/// Standard 1080p @ 30 fps 2-lane MIPI pixel rate in Hz (`2200 * 1125 * 30`).
pub const PIXEL_RATE_1080P30_HZ: u32 = 74_250_000;

/// Maximum 15-bit vertical total size (`VTS`, `0x320E`/`0x320F`).
pub const VTS_MAX: u16 = 0x7FFF;
/// Minimum vertical blanking lines added to active height for `min_vts()`.
pub const VBLANK_MIN: u16 = 45;
/// Minimum exposure in whole lines (`4` half-lines = `2` lines).
pub const EXPOSURE_MIN: u16 = 2;
/// Required margin between `VTS` and maximum exposure in whole lines (`vts - 6`).
pub const EXPOSURE_MARGIN: u16 = 6;

/// Software-reset settle time in milliseconds.
const SOFT_RESET_WAIT_MS: u32 = 10;

/// `FLIP_MIRROR` (`0x3221`) horizontal mirror bitmask.
const MIRROR_MASK: u8 = 0x06;
/// `FLIP_MIRROR` (`0x3221`) vertical flip bitmask.
const FLIP_MASK: u8 = 0x60;
/// `TEST_PATTERN` (`0x4501`) color-bar enable bit.
const TEST_PATTERN_COLOR_BAR: u8 = 0x08;
/// `GROUP_HOLD` (`0x3812`) start / launch values.
const GROUP_HOLD_START: u8 = 0x00;
const GROUP_HOLD_LAUNCH: u8 = 0x30;

/// SmartSens SC2336 16-bit register addresses (`esp_cam_sensor` / Linux `sc2336.c`).
pub mod reg {
    /// Mode select (`0x00` = software standby, `0x01` = streaming).
    pub const MODE_SELECT: u16 = 0x0100;
    /// Software reset (`0x01` = trigger reset).
    pub const SOFTWARE_RESET: u16 = 0x0103;
    /// Product ID high byte (`0xCB`).
    pub const CHIP_ID_HI: u16 = 0x3107;
    /// Product ID low byte (`0x3A`).
    pub const CHIP_ID_LO: u16 = 0x3108;
    /// Active output window width high byte.
    pub const WIN_WIDTH_HI: u16 = 0x3208;
    /// Active output window width low byte.
    pub const WIN_WIDTH_LO: u16 = 0x3209;
    /// Active output window height high byte.
    pub const WIN_HEIGHT_HI: u16 = 0x320A;
    /// Active output window height low byte.
    pub const WIN_HEIGHT_LO: u16 = 0x320B;
    /// Horizontal total size (`HTS`) high byte.
    pub const HTS_HI: u16 = 0x320C;
    /// Horizontal total size (`HTS`) low byte.
    pub const HTS_LO: u16 = 0x320D;
    /// Vertical total size (`VTS`) high byte (bits `[6:0]`).
    pub const VTS_HI: u16 = 0x320E;
    /// Vertical total size (`VTS`) low byte.
    pub const VTS_LO: u16 = 0x320F;
    /// Horizontal mirror (`0x06`) and vertical flip (`0x60`) control.
    pub const FLIP_MIRROR: u16 = 0x3221;
    /// Atomic register group hold (`0x00` = hold, `0x30` = launch).
    pub const GROUP_HOLD: u16 = 0x3812;
    /// Exposure high byte (bits `[3:0]` = `half_lines[15:12]`).
    pub const EXPOSURE_HI: u16 = 0x3E00;
    /// Exposure middle byte (`half_lines[11:4]`).
    pub const EXPOSURE_MID: u16 = 0x3E01;
    /// Exposure low byte (bits `[7:4]` = `half_lines[3:0]`).
    pub const EXPOSURE_LO: u16 = 0x3E02;
    /// Coarse digital gain (`0x00` = 1x, `0x01` = 2x, `0x03` = 4x).
    pub const DIG_GAIN: u16 = 0x3E06;
    /// Fine digital gain (`0x80` = 1.0x .. `0xFF` = 255/128).
    pub const DIG_FINE_GAIN: u16 = 0x3E07;
    /// Analog gain (`0x00`=1x, `0x08`=2x, `0x09`=4x, `0x0B`=8x, `0x0F`=16x, `0x1F`=32x).
    pub const ANA_GAIN: u16 = 0x3E09;
    /// Built-in test pattern control (bit 3 = `0x08` color bars).
    pub const TEST_PATTERN: u16 = 0x4501;
}

/// One 16-bit register / 8-bit value pair for caller-supplied initialization tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RegVal {
    /// 16-bit SCCB register address.
    pub reg: u16,
    /// 8-bit value to write.
    pub val: u8,
}

impl RegVal {
    /// Constructs a register-value entry.
    pub const fn new(reg: u16, val: u8) -> Self {
        Self { reg, val }
    }
}

/// Raw Bayer pixel bit depth on the 2-lane MIPI-CSI bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RawFormat {
    /// 8-bit `SBGGR8` (MIPI CSI-2 data type `0x2A`).
    Raw8,
    /// 10-bit `SBGGR10` packed (MIPI CSI-2 data type `0x2B`).
    #[default]
    Raw10,
}

impl RawFormat {
    /// MIPI CSI-2 data type code (`0x2A` for RAW8, `0x2B` for RAW10).
    pub const fn csi_data_type(self) -> u8 {
        match self {
            Self::Raw8 => 0x2A,
            Self::Raw10 => 0x2B,
        }
    }

    /// Bits per pixel (`8` or `10`).
    pub const fn bits(self) -> u8 {
        match self {
            Self::Raw8 => 8,
            Self::Raw10 => 10,
        }
    }
}

/// Built-in SC2336 timing presets (2-lane MIPI-CSI, 24 MHz `XCLK`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Mode {
    /// `1920x1080` 30 fps full-FOV, 10-bit `SBGGR10` (`HTS=2200`, `VTS=1125`, `74.25 MHz`).
    #[default]
    Hd1080pRaw10,
    /// `1920x1080` 30 fps full-FOV, 8-bit `SBGGR8` (`HTS=2200`, `VTS=1125`, `74.25 MHz`).
    Hd1080pRaw8,
    /// `1280x720` 30 fps center-cropped 16:9, 10-bit `SBGGR10` (`HTS=1650`, `VTS=750`, `37.125 MHz`).
    Hd720pRaw10,
    /// `640x480` 30 fps subsampled VGA, 10-bit `SBGGR10` (`HTS=2200`, `VTS=562`, `37.125 MHz`).
    Vga640x480Raw10,
}

impl Mode {
    /// Returns the geometry and timing metadata for this mode.
    pub const fn info(self) -> ModeInfo {
        match self {
            Self::Hd1080pRaw10 => ModeInfo {
                width: 1920,
                height: 1080,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 2200,
                vts: 1125,
                pixel_rate_hz: PIXEL_RATE_1080P30_HZ,
            },
            Self::Hd1080pRaw8 => ModeInfo {
                width: 1920,
                height: 1080,
                fps: 30,
                format: RawFormat::Raw8,
                hts: 2200,
                vts: 1125,
                pixel_rate_hz: PIXEL_RATE_1080P30_HZ,
            },
            Self::Hd720pRaw10 => ModeInfo {
                width: 1280,
                height: 720,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 1650,
                vts: 750,
                pixel_rate_hz: 37_125_000,
            },
            Self::Vga640x480Raw10 => ModeInfo {
                width: 640,
                height: 480,
                fps: 30,
                format: RawFormat::Raw10,
                hts: 2200,
                vts: 562,
                pixel_rate_hz: 37_125_000,
            },
        }
    }
}

/// Geometry and timing metadata for an SC2336 mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeInfo {
    /// Active output width in pixels.
    pub width: u16,
    /// Active output height in pixels.
    pub height: u16,
    /// Nominal frames per second.
    pub fps: u16,
    /// Raw Bayer pixel depth on the MIPI-CSI link.
    pub format: RawFormat,
    /// Horizontal total size (`HTS`) in pixels.
    pub hts: u16,
    /// Default vertical total size (`VTS`) in lines.
    pub vts: u16,
    /// Nominal pixel rate in Hz.
    pub pixel_rate_hz: u32,
}

impl ModeInfo {
    /// Pure-integer conversion from exposure time in microseconds to whole exposure lines
    /// (rounded to the nearest line, clamped to `EXPOSURE_MIN..=VTS_MAX`).
    pub const fn exposure_us_to_lines(self, exposure_us: u32) -> u16 {
        let denom = 1_000_000u64 * self.hts as u64;
        if denom == 0 {
            return EXPOSURE_MIN;
        }
        let num = (exposure_us as u64) * (self.pixel_rate_hz as u64);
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

    /// Pure-integer conversion from whole exposure `lines` to microseconds (rounded to nearest
    /// microsecond, saturating at `u32::MAX`).
    pub const fn lines_to_exposure_us(self, lines: u16) -> u32 {
        let rate = self.pixel_rate_hz as u64;
        if rate == 0 {
            return 0;
        }
        let num = (lines as u64) * (self.hts as u64) * 1_000_000u64;
        let rounded = num.saturating_add(rate / 2);
        let us = if self.pixel_rate_hz == PIXEL_RATE_1080P30_HZ {
            // 74_250_000 = 250_000 * 297 = 16 * 15_625 * 297 -> exact 32-bit chunking.
            div_u64_by_u16(div_u64_by_u16(rounded >> 4, 15_625), 297)
        } else if self.pixel_rate_hz == 37_125_000 {
            // 37_125_000 = 125_000 * 297 = 8 * 15_625 * 297 -> exact 32-bit chunking.
            div_u64_by_u16(div_u64_by_u16(rounded >> 3, 15_625), 297)
        } else {
            div_u64_fallback(rounded, rate)
        };
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame rate in tenths of a hertz (`Hz * 10`, e.g. `300` = `30.0 fps`) for a
    /// given vertical total size `vts` (returns `0` if `vts == 0` or `hts == 0`).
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

    /// Minimum valid `VTS` for this mode (`height + VBLANK_MIN`, clamped to `VTS_MAX`).
    pub const fn min_vts(self) -> u16 {
        let min = self.height.saturating_add(VBLANK_MIN);
        if min > VTS_MAX { VTS_MAX } else { min }
    }

    /// Maximum achievable frame rate in tenths of a hertz (`Hz * 10`) at [`min_vts`](Self::min_vts).
    pub const fn max_fps_x10(self) -> u32 {
        self.frame_rate_hz_x10(self.min_vts())
    }

    /// Pure-integer `VTS` needed to hit `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`), rounded to
    /// the nearest line and clamped to `[min_vts(), VTS_MAX]`. Returns `None` if `fps_x10 == 0`.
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
        let min = self.min_vts() as u64;
        let max = VTS_MAX as u64;
        if vts < min {
            Some(min as u16)
        } else if vts > max {
            Some(VTS_MAX)
        } else {
            Some(vts as u16)
        }
    }

    /// Pure-integer frame period in microseconds for a given vertical total size `vts`.
    pub const fn frame_period_us(self, vts: u16) -> u32 {
        self.lines_to_exposure_us(vts)
    }

    /// Pure-integer `VTS` needed to hit `target_period_us` microseconds, rounded to the nearest
    /// line and clamped to `[min_vts(), VTS_MAX]`.
    pub const fn vts_for_target_period_us(self, target_period_us: u32) -> u16 {
        let lines = self.exposure_us_to_lines(target_period_us);
        let min = self.min_vts();
        if lines < min {
            min
        } else if lines > VTS_MAX {
            VTS_MAX
        } else {
            lines
        }
    }

    /// Computes whole exposure lines for `desired_us`, strictly capped inside the active `vts`
    /// frame period minus `vblank_guard_us` and the SC2336 `VTS - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned line count is in `EXPOSURE_MIN..=max(vts - 6, EXPOSURE_MIN)` and
    /// never stretches frame duration during auto-exposure updates.
    pub const fn budget_capped_exposure_lines(
        self,
        vts: u16,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u16 {
        let hw_max = max_exposure_lines(vts);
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
        if lines > EXPOSURE_MIN && self.lines_to_exposure_us(lines) > budget_us {
            lines -= 1;
        }
        if lines < EXPOSURE_MIN {
            EXPOSURE_MIN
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
    let fhd = Mode::Hd1080pRaw10.info();
    let hd = Mode::Hd720pRaw10.info();
    let vga = Mode::Vga640x480Raw10.info();
    assert!(fhd.frame_period_us(fhd.vts) > 33_000);
    assert!(fhd.max_exposure_us(fhd.vts, 500) <= fhd.frame_period_us(fhd.vts) - 500);
    assert!(fhd.budget_capped_exposure_lines(fhd.vts, u32::MAX, 0) <= fhd.vts - EXPOSURE_MARGIN);
    assert!(hd.frame_period_us(hd.vts) > 33_000);
    assert!(hd.max_exposure_us(hd.vts, 500) <= hd.frame_period_us(hd.vts) - 500);
    assert!(hd.budget_capped_exposure_lines(hd.vts, u32::MAX, 0) <= hd.vts - EXPOSURE_MARGIN);
    assert!(vga.frame_period_us(vga.vts) > 33_000);
    assert!(vga.max_exposure_us(vga.vts, 500) <= vga.frame_period_us(vga.vts) - 500);
    assert!(vga.budget_capped_exposure_lines(vga.vts, u32::MAX, 0) <= vga.vts - EXPOSURE_MARGIN);
};

/// Exact `n / 1_000_000` using only 32-bit unsigned divisions (`1_000_000 = 64 * 15_625`),
/// avoiding 64-bit `__udivdi3` runtime helpers on 32-bit MCUs.
const fn div_u64_by_1_000_000(n: u64) -> u64 {
    div_u64_by_u16(n >> 6, 15_625)
}

/// Exact `n / d` for `d != 0` using only 32-bit unsigned divisions (3-step 16-bit chunking),
/// avoiding 64-bit `__udivdi3` runtime helpers on 32-bit MCUs.
const fn div_u64_by_u16(n: u64, d: u16) -> u64 {
    let d32 = d as u32;
    if n <= u32::MAX as u64 {
        return ((n as u32) / d32) as u64;
    }
    let hi = (n >> 32) as u32;
    let q_hi = hi / d32;
    let r1 = hi % d32;
    let mid = ((n >> 16) as u32) & 0xFFFF;
    let t1 = (r1 << 16) | mid;
    let q_mid = t1 / d32;
    let r2 = t1 % d32;
    let lo = (n as u32) & 0xFFFF;
    let t2 = (r2 << 16) | lo;
    let q_lo = t2 / d32;
    ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64)
}

/// Exact `n / d` (`d != 0`) without calling `__udivdi3` on 32-bit targets.
const fn div_u64_fallback(n: u64, d: u64) -> u64 {
    if n <= u32::MAX as u64 && d <= u32::MAX as u64 {
        return ((n as u32) / (d as u32)) as u64;
    }
    let mut q = 0u64;
    let mut r = 0u64;
    let mut bit = 64u32;
    while bit > 0 {
        bit -= 1;
        r = (r << 1) | ((n >> bit) & 1);
        if r >= d {
            r -= d;
            q |= 1u64 << bit;
        }
    }
    q
}

/// Encoded SC2336 analog + digital gain registers (`0x3E09`, `0x3E06`, `0x3E07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GainRegs {
    /// Analog gain register (`0x3E09`: `0x00`=1x, `0x08`=2x, `0x09`=4x, `0x0B`=8x, `0x0F`=16x,
    /// `0x1F`=32x).
    pub ana_gain: u8,
    /// Coarse digital gain register (`0x3E06`: `0x00`=1x, `0x01`=2x, `0x03`=4x).
    pub dig_gain: u8,
    /// Fine digital gain register (`0x3E07`: `0x80`=1.0x .. `0xFF`=255/128).
    pub dig_fine_gain: u8,
}

impl GainRegs {
    /// Unity 1.0x gain (`ana = 0x00`, `dig = 0x00`, `fine = 0x80`).
    pub const UNITY: Self = Self {
        ana_gain: 0x00,
        dig_gain: 0x00,
        dig_fine_gain: 0x80,
    };

    /// Converts these gain register settings back to an exact Q8.8 fixed-point multiplier
    /// (`256` = `1.0x`, saturating at `u16::MAX`).
    pub const fn to_q8(self) -> u16 {
        let ana_shift: u32 = match self.ana_gain {
            0x00 => 0,
            0x08 => 1,
            0x09 => 2,
            0x0B => 3,
            0x0F => 4,
            0x1F => 5,
            _ => 0,
        };
        let dig_shift: u32 = match self.dig_gain {
            0x00 => 0,
            0x01 => 1,
            0x03 => 2,
            _ => 0,
        };
        // fine is in units of 1/128 -> * 2 gives Q8.8 (units of 1/256).
        let q8 = (self.dig_fine_gain as u32) << (ana_shift + dig_shift + 1);
        if q8 > u16::MAX as u32 {
            u16::MAX
        } else {
            q8 as u16
        }
    }
}

/// Pure-integer conversion from a Q8.8 fixed-point gain multiplier (`256` = `1.0x`, `512` = `2.0x`,
/// up to `65535` ≈ `256x`) to SC2336 analog + digital gain registers (`0x3E09`, `0x3E06`,
/// `0x3E07`). Zero float, zero division.
pub const fn gain_q8_to_regs(gain_q8: u16) -> GainRegs {
    const OCTAVE_MAP: [(u8, u8); 8] = [
        (0x00, 0x00), // 1x..2x   (ana 1x,  dig 1x)
        (0x08, 0x00), // 2x..4x   (ana 2x,  dig 1x)
        (0x09, 0x00), // 4x..8x   (ana 4x,  dig 1x)
        (0x0B, 0x00), // 8x..16x  (ana 8x,  dig 1x)
        (0x0F, 0x00), // 16x..32x (ana 16x, dig 1x)
        (0x1F, 0x00), // 32x..64x (ana 32x, dig 1x)
        (0x1F, 0x01), // 64x..128x (ana 32x, dig 2x)
        (0x1F, 0x03), // 128x..256x (ana 32x, dig 4x)
    ];

    if gain_q8 <= 256 {
        return GainRegs::UNITY;
    }

    let g = gain_q8 as u32;
    // Find octave in 0..=7 such that (256 << octave) <= g < (512 << octave).
    let mut octave: usize = 0;
    while octave < 7 && g >= (512u32 << octave) {
        octave += 1;
    }

    // fine = round(g / (2 << octave)) in 0x80..=0x100.
    let shift = (octave as u32) + 1;
    let half = 1u32 << (shift - 1);
    let mut fine = (g + half) >> shift;
    if fine >= 0x100 {
        if octave < 7 {
            octave += 1;
            fine = 0x80;
        } else {
            fine = 0xFF;
        }
    }
    if fine < 0x80 {
        fine = 0x80;
    }

    let (ana_gain, dig_gain) = OCTAVE_MAP[octave];
    GainRegs {
        ana_gain,
        dig_gain,
        dig_fine_gain: fine as u8,
    }
}

/// Packs a half-line exposure count (`0..=0xFFFF`) into SC2336 registers
/// `[EXPOSURE_HI (0x3E00), EXPOSURE_MID (0x3E01), EXPOSURE_LO (0x3E02)]`.
pub const fn pack_exposure_half_lines(half_lines: u16) -> [u8; 3] {
    [
        ((half_lines >> 12) & 0x0F) as u8,
        ((half_lines >> 4) & 0xFF) as u8,
        ((half_lines & 0x0F) << 4) as u8,
    ]
}

/// Unpacks SC2336 registers `[EXPOSURE_HI, EXPOSURE_MID, EXPOSURE_LO]` back to half-lines.
pub const fn unpack_exposure_half_lines(regs: [u8; 3]) -> u16 {
    (((regs[0] & 0x0F) as u16) << 12) | ((regs[1] as u16) << 4) | ((regs[2] as u16) >> 4)
}

/// Built-in test patterns controlled by `TEST_PATTERN` (`0x4501`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TestPattern {
    /// Normal sensor image output.
    #[default]
    Disabled,
    /// Vertical color bar test pattern (`0x4501` bit 3 = `0x08`).
    ColorBars,
}

/// Initial sensor configuration passed to [`Sc2336::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SensorConfig {
    /// 7-bit I2C / SCCB address (default [`DEFAULT_ADDRESS`] = `0x30`).
    pub address: u8,
    /// Horizontal mirror state.
    pub hflip: bool,
    /// Vertical flip state.
    pub vflip: bool,
}

impl Default for SensorConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS,
            hflip: false,
            vflip: false,
        }
    }
}

impl SensorConfig {
    /// Default configuration at `address`.
    pub const fn new(address: u8) -> Self {
        Self {
            address,
            hflip: false,
            vflip: false,
        }
    }

    /// Sets horizontal mirror and vertical flip flags.
    pub const fn with_flips(mut self, hflip: bool, vflip: bool) -> Self {
        self.hflip = hflip;
        self.vflip = vflip;
        self
    }
}

/// Generic SmartSens SC2336 2 MP 2-lane MIPI-CSI camera sensor driver over I2C / SCCB.
#[derive(Debug)]
pub struct Sc2336<I> {
    bus: I,
    config: SensorConfig,
    configured: bool,
    mode_info: ModeInfo,
    vts: u16,
    exposure_lines: u16,
    gain: GainRegs,
    streaming: bool,
    test_pattern: TestPattern,
}

impl<I> Sc2336<I> {
    /// Creates a new driver on `bus` with `config` without touching the bus yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `config.address` is outside `0x08..=0x77`.
    pub fn new(bus: I, config: SensorConfig) -> Result<Self> {
        if !(0x08..=0x77).contains(&config.address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mode_info = Mode::default().info();
        let vts = mode_info.vts;
        let exposure_lines = max_exposure_lines(vts);
        Ok(Self {
            bus,
            config,
            configured: false,
            mode_info,
            vts,
            exposure_lines,
            gain: GainRegs::UNITY,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x30`).
    pub const fn with_default_address(bus: I) -> Self {
        let mode_info = Mode::Hd1080pRaw10.info();
        let vts = mode_info.vts;
        let exposure_lines = max_exposure_lines(vts);
        Self {
            bus,
            config: SensorConfig {
                address: DEFAULT_ADDRESS,
                hflip: false,
                vflip: false,
            },
            configured: false,
            mode_info,
            vts,
            exposure_lines,
            gain: GainRegs::UNITY,
            streaming: false,
            test_pattern: TestPattern::Disabled,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.config.address
    }

    /// Returns the active sensor configuration.
    pub const fn config(&self) -> SensorConfig {
        self.config
    }

    /// Returns the active mode timing metadata.
    pub const fn mode_info(&self) -> ModeInfo {
        self.mode_info
    }

    /// Returns the active vertical total size (`VTS`) in lines.
    pub const fn vts(&self) -> u16 {
        self.vts
    }

    /// Returns the active exposure time in whole lines.
    pub const fn exposure_lines(&self) -> u16 {
        self.exposure_lines
    }

    /// Returns the active gain register tuple.
    pub const fn gain_regs(&self) -> GainRegs {
        self.gain
    }

    /// Returns the active Q8.8 gain multiplier (`256` = `1.0x`).
    pub const fn gain_q8(&self) -> u16 {
        self.gain.to_q8()
    }

    /// Returns the current frame rate in tenths of a hertz (`Hz * 10`).
    pub const fn frame_rate_hz_x10(&self) -> u32 {
        self.mode_info.frame_rate_hz_x10(self.vts)
    }

    /// Returns the active frame period in microseconds.
    pub const fn frame_period_us(&self) -> u32 {
        self.mode_info.frame_period_us(self.vts)
    }

    /// Returns the maximum safe exposure in microseconds that fits within the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(&self, vblank_guard_us: u32) -> u32 {
        self.mode_info.max_exposure_us(self.vts, vblank_guard_us)
    }

    /// Returns whether the sensor is currently streaming.
    pub const fn is_streaming(&self) -> bool {
        self.streaming
    }

    /// Returns the currently selected test pattern.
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
}

impl<I> SensorTimingInfo for Sc2336<I> {
    fn clock_profile(&self) -> SensorClockProfile {
        if !self.configured {
            return SensorClockProfile::ZERO;
        }
        let (xclk_hz, pll_mult, pll_prediv, pll_sysdiv) = match self.mode_info.pixel_rate_hz {
            PIXEL_RATE_1080P30_HZ => (24_000_000, 99, 2, 16),
            37_125_000 => (24_000_000, 99, 4, 16),
            rate => (rate, 1, 1, 1),
        };
        SensorClockProfile {
            xclk_hz,
            pll_mult,
            pll_prediv,
            pll_sysdiv,
            hts: self.mode_info.hts,
            vts: self.vts,
            active_height: self.mode_info.height,
            bpp: self.mode_info.format.bits(),
            lanes: 2,
        }
    }
}

const fn max_exposure_lines(vts: u16) -> u16 {
    let max = vts.saturating_sub(EXPOSURE_MARGIN);
    if max < EXPOSURE_MIN {
        EXPOSURE_MIN
    } else {
        max
    }
}

impl<I: I2c> Sc2336<I> {
    /// Reads the 16-bit product ID from `CHIP_ID_HI` (`0x3107`) and `CHIP_ID_LO` (`0x3108`).
    pub fn chip_id(&mut self) -> Result<u16> {
        let hi = self.read_reg(reg::CHIP_ID_HI)?;
        let lo = self.read_reg(reg::CHIP_ID_LO)?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Non-destructively verifies that `chip_id() == CHIP_ID` (`0xCB3A`). Returns `NO_DEVICE`
    /// on mismatch without writing any register.
    pub fn probe(&mut self) -> Result<()> {
        if self.chip_id()? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Issues a software reset (`0x0103 = 0x01`) and waits 10 ms for internal logic settle.
    pub fn soft_reset<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        self.write_reg(reg::SOFTWARE_RESET, 0x01)?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS);
        Ok(())
    }

    /// Probes the sensor, runs software reset, enters standby, replays a caller-supplied
    /// `table` (for example from `sc2336_settings.h`), applies `info`'s active timing and
    /// initial exposure/gain/flip settings, and leaves the sensor in standby ready for
    /// [`stream_on`](Self::stream_on).
    pub fn init_with_table<D: DelayNs>(
        &mut self,
        table: &[RegVal],
        info: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        if info.hts == 0 || info.vts == 0 || info.vts > VTS_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe()?;
        self.soft_reset(delay)?;
        self.write_reg(reg::MODE_SELECT, 0x00)?;

        for entry in table {
            self.write_reg(entry.reg, entry.val)?;
        }

        self.mode_info = info;
        self.vts = info.vts;
        self.write_u16(reg::WIN_WIDTH_HI, info.width)?;
        self.write_u16(reg::WIN_HEIGHT_HI, info.height)?;
        self.write_u16(reg::HTS_HI, info.hts)?;
        self.write_u16(reg::VTS_HI, info.vts)?;
        self.set_flips(self.config.hflip, self.config.vflip)?;
        self.set_exposure_lines(max_exposure_lines(info.vts))?;
        self.set_gain_regs(GainRegs::UNITY)?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Configures one of the built-in timing presets (`Mode`) using the portable window, timing,
    /// flip, exposure, and gain registers. Leaves the sensor in standby ready for
    /// [`stream_on`](Self::stream_on).
    pub fn configure_mode<D: DelayNs>(&mut self, mode: Mode, delay: &mut D) -> Result<()> {
        self.init_with_table(&[], mode.info(), delay)
    }

    /// Starts MIPI-CSI streaming (`MODE_SELECT` = `0x01`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x01)?;
        self.streaming = true;
        Ok(())
    }

    /// Stops MIPI-CSI streaming and enters software standby (`MODE_SELECT` = `0x00`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(reg::MODE_SELECT, 0x00)?;
        self.streaming = false;
        Ok(())
    }

    /// Sets vertical total size (`VTS`, `0x320E`/`0x320F`), clamped to `[min_vts(), VTS_MAX]`.
    /// If the current exposure exceeds `vts - EXPOSURE_MARGIN`, shrinks exposure to stay valid.
    pub fn set_vts(&mut self, vts: u16) -> Result<u16> {
        let clamped = vts.clamp(self.mode_info.min_vts(), VTS_MAX);
        self.write_u16(reg::VTS_HI, clamped)?;
        self.vts = clamped;
        let max_exp = max_exposure_lines(clamped);
        if self.exposure_lines > max_exp {
            self.set_exposure_lines(max_exp)?;
        }
        Ok(clamped)
    }

    /// Adjusts `VTS` to target `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`), returning the
    /// achieved frame rate in tenths of a hertz. Returns `INVALID_ARGUMENT` if `fps_x10 == 0`.
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode_info
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied_vts = self.set_vts(target_vts)?;
        Ok(self.mode_info.frame_rate_hz_x10(applied_vts))
    }

    /// Sets exposure time in whole sensor lines, clamped to `[EXPOSURE_MIN, vts - EXPOSURE_MARGIN]`,
    /// writing `EXPOSURE_HI..=LO` (`0x3E00..=0x3E02`) in half-line units.
    pub fn set_exposure_lines(&mut self, lines: u16) -> Result<u16> {
        let clamped = lines.clamp(EXPOSURE_MIN, max_exposure_lines(self.vts));
        let half_lines = clamped.saturating_mul(2);
        let bytes = pack_exposure_half_lines(half_lines);
        self.write_reg(reg::EXPOSURE_HI, bytes[0])?;
        self.write_reg(reg::EXPOSURE_MID, bytes[1])?;
        self.write_reg(reg::EXPOSURE_LO, bytes[2])?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Sets exposure time in microseconds, clamped to the active `VTS`, returning the whole
    /// lines written.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode_info.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines(lines)
    }

    /// Sets exposure time in microseconds, strictly capped to fit inside the active frame period
    /// minus `vblank_guard_us` and the hardware `VTS - EXPOSURE_MARGIN` margin, returning the
    /// whole lines written.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines =
            self.mode_info
                .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines(lines)
    }

    /// Writes explicit analog and digital gain register settings (`0x3E09`, `0x3E06`, `0x3E07`).
    pub fn set_gain_regs(&mut self, regs: GainRegs) -> Result<GainRegs> {
        self.write_reg(reg::ANA_GAIN, regs.ana_gain)?;
        self.write_reg(reg::DIG_GAIN, regs.dig_gain)?;
        self.write_reg(reg::DIG_FINE_GAIN, regs.dig_fine_gain)?;
        self.gain = regs;
        Ok(regs)
    }

    /// Sets total gain from a Q8.8 fixed-point multiplier (`256` = `1.0x`), returning the
    /// quantized Q8.8 gain actually programmed.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        self.set_gain_regs(regs)?;
        Ok(regs.to_q8())
    }

    /// Atomically updates exposure (lines) and gain (Q8.8) inside a SmartSens group-hold
    /// transaction (`0x3812 = 0x00` ... `0x3812 = 0x30`).
    pub fn set_exposure_and_gain_atomic(
        &mut self,
        exposure_lines: u16,
        gain_q8: u16,
    ) -> Result<(u16, u16)> {
        self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_START)?;
        let res = (|| {
            let applied_exp = self.set_exposure_lines(exposure_lines)?;
            let applied_gain = self.set_gain_q8(gain_q8)?;
            Ok((applied_exp, applied_gain))
        })();
        let launch_res = self.write_reg(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH);
        let applied = res?;
        launch_res?;
        Ok(applied)
    }

    /// Updates horizontal mirror (`0x06`) and vertical flip (`0x60`) bits in `FLIP_MIRROR` (`0x3221`).
    pub fn set_flips(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let cur = self.read_reg(reg::FLIP_MIRROR)?;
        let mut next = cur & !(MIRROR_MASK | FLIP_MASK);
        if hflip {
            next |= MIRROR_MASK;
        }
        if vflip {
            next |= FLIP_MASK;
        }
        self.write_reg(reg::FLIP_MIRROR, next)?;
        self.config.hflip = hflip;
        self.config.vflip = vflip;
        Ok(())
    }

    /// Sets horizontal mirror while preserving vertical flip.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(flip, self.config.vflip)
    }

    /// Sets vertical flip while preserving horizontal mirror.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(self.config.hflip, flip)
    }

    /// Enables or disables the built-in color-bar test pattern (`TEST_PATTERN`, `0x4501`).
    pub fn set_test_pattern(&mut self, pattern: TestPattern) -> Result<()> {
        let cur = self.read_reg(reg::TEST_PATTERN)?;
        let next = match pattern {
            TestPattern::Disabled => cur & !TEST_PATTERN_COLOR_BAR,
            TestPattern::ColorBars => cur | TEST_PATTERN_COLOR_BAR,
        };
        self.write_reg(reg::TEST_PATTERN, next)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Reads one 8-bit register using a 16-bit big-endian register address.
    pub fn read_reg(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut buf)
            .map_err(i2c_status)?;
        Ok(buf[0])
    }

    /// Writes one 8-bit register using a 16-bit big-endian register address.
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

impl<I: I2c> CameraControl for Sc2336<I> {
    fn stream_on(&mut self) -> Result<()> {
        Sc2336::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Sc2336::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Sc2336::set_exposure_us(self, exposure_us).map(u32::from)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Sc2336::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Sc2336::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Sc2336::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Sc2336::set_vflip(self, flip)
    }
}

impl<I: I2c> BudgetCappedExposure for Sc2336<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc2336::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc2336::max_exposure_us(self, vblank_guard_us))
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc2336::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us).map(u32::from)
    }
}

impl<I: I2c> FrameRateVtsControl for Sc2336<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode_info.min_vts(), VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc2336::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode_info.vts_for_target_period_us(target_period_us)
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Sc2336::set_vts(self, vts)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Sc2336<I> {
    /// Async twin of [`chip_id`](Self::chip_id).
    pub async fn chip_id_async(&mut self) -> Result<u16> {
        let hi = self.read_reg_async(reg::CHIP_ID_HI).await?;
        let lo = self.read_reg_async(reg::CHIP_ID_LO).await?;
        Ok(u16::from_be_bytes([hi, lo]))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<()> {
        if self.chip_id_async().await? != CHIP_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(())
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        self.write_reg_async(reg::SOFTWARE_RESET, 0x01).await?;
        self.configured = false;
        self.streaming = false;
        delay.delay_ms(SOFT_RESET_WAIT_MS).await;
        Ok(())
    }

    /// Async twin of [`init_with_table`](Self::init_with_table).
    pub async fn init_with_table_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        table: &[RegVal],
        info: ModeInfo,
        delay: &mut D,
    ) -> Result<()> {
        if info.hts == 0 || info.vts == 0 || info.vts > VTS_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.probe_async().await?;
        self.soft_reset_async(delay).await?;
        self.write_reg_async(reg::MODE_SELECT, 0x00).await?;

        for entry in table {
            self.write_reg_async(entry.reg, entry.val).await?;
        }

        self.mode_info = info;
        self.vts = info.vts;
        self.write_u16_async(reg::WIN_WIDTH_HI, info.width).await?;
        self.write_u16_async(reg::WIN_HEIGHT_HI, info.height)
            .await?;
        self.write_u16_async(reg::HTS_HI, info.hts).await?;
        self.write_u16_async(reg::VTS_HI, info.vts).await?;
        self.set_flips_async(self.config.hflip, self.config.vflip)
            .await?;
        self.set_exposure_lines_async(max_exposure_lines(info.vts))
            .await?;
        self.set_gain_regs_async(GainRegs::UNITY).await?;
        self.configured = true;
        self.streaming = false;
        Ok(())
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        mode: Mode,
        delay: &mut D,
    ) -> Result<()> {
        self.init_with_table_async(&[], mode.info(), delay).await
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
        let clamped = vts.clamp(self.mode_info.min_vts(), VTS_MAX);
        self.write_u16_async(reg::VTS_HI, clamped).await?;
        self.vts = clamped;
        let max_exp = max_exposure_lines(clamped);
        if self.exposure_lines > max_exp {
            self.set_exposure_lines_async(max_exp).await?;
        }
        Ok(clamped)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let target_vts = self
            .mode_info
            .vts_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied_vts = self.set_vts_async(target_vts).await?;
        Ok(self.mode_info.frame_rate_hz_x10(applied_vts))
    }

    /// Async twin of [`set_exposure_lines`](Self::set_exposure_lines).
    pub async fn set_exposure_lines_async(&mut self, lines: u16) -> Result<u16> {
        let clamped = lines.clamp(EXPOSURE_MIN, max_exposure_lines(self.vts));
        let half_lines = clamped.saturating_mul(2);
        let bytes = pack_exposure_half_lines(half_lines);
        self.write_reg_async(reg::EXPOSURE_HI, bytes[0]).await?;
        self.write_reg_async(reg::EXPOSURE_MID, bytes[1]).await?;
        self.write_reg_async(reg::EXPOSURE_LO, bytes[2]).await?;
        self.exposure_lines = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u16> {
        let lines = self.mode_info.exposure_us_to_lines(exposure_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u16> {
        let lines =
            self.mode_info
                .budget_capped_exposure_lines(self.vts, desired_us, vblank_guard_us);
        self.set_exposure_lines_async(lines).await
    }

    /// Async twin of [`set_gain_regs`](Self::set_gain_regs).
    pub async fn set_gain_regs_async(&mut self, regs: GainRegs) -> Result<GainRegs> {
        self.write_reg_async(reg::ANA_GAIN, regs.ana_gain).await?;
        self.write_reg_async(reg::DIG_GAIN, regs.dig_gain).await?;
        self.write_reg_async(reg::DIG_FINE_GAIN, regs.dig_fine_gain)
            .await?;
        self.gain = regs;
        Ok(regs)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        let regs = gain_q8_to_regs(gain_q8);
        self.set_gain_regs_async(regs).await?;
        Ok(regs.to_q8())
    }

    /// Async twin of [`set_exposure_and_gain_atomic`](Self::set_exposure_and_gain_atomic).
    pub async fn set_exposure_and_gain_atomic_async(
        &mut self,
        exposure_lines: u16,
        gain_q8: u16,
    ) -> Result<(u16, u16)> {
        self.write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_START)
            .await?;
        let res = async {
            let applied_exp = self.set_exposure_lines_async(exposure_lines).await?;
            let applied_gain = self.set_gain_q8_async(gain_q8).await?;
            Ok((applied_exp, applied_gain))
        }
        .await;
        let launch_res = self
            .write_reg_async(reg::GROUP_HOLD, GROUP_HOLD_LAUNCH)
            .await;
        let applied = res?;
        launch_res?;
        Ok(applied)
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, hflip: bool, vflip: bool) -> Result<()> {
        let cur = self.read_reg_async(reg::FLIP_MIRROR).await?;
        let mut next = cur & !(MIRROR_MASK | FLIP_MASK);
        if hflip {
            next |= MIRROR_MASK;
        }
        if vflip {
            next |= FLIP_MASK;
        }
        self.write_reg_async(reg::FLIP_MIRROR, next).await?;
        self.config.hflip = hflip;
        self.config.vflip = vflip;
        Ok(())
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(flip, self.config.vflip).await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(self.config.hflip, flip).await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: TestPattern) -> Result<()> {
        let cur = self.read_reg_async(reg::TEST_PATTERN).await?;
        let next = match pattern {
            TestPattern::Disabled => cur & !TEST_PATTERN_COLOR_BAR,
            TestPattern::ColorBars => cur | TEST_PATTERN_COLOR_BAR,
        };
        self.write_reg_async(reg::TEST_PATTERN, next).await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u16) -> Result<u8> {
        let addr = register.to_be_bytes();
        let mut buf = [0u8; 1];
        self.bus
            .write_read(self.config.address, &addr, &mut buf)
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Sc2336<I> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Sc2336::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Sc2336::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Sc2336::set_exposure_us_async(self, exposure_us)
            .await
            .map(u32::from)
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Sc2336::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Sc2336::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Sc2336::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Sc2336::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Sc2336<I> {
    fn frame_period_us(&self) -> Option<u32> {
        Some(Sc2336::frame_period_us(self))
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Some(Sc2336::max_exposure_us(self, vblank_guard_us))
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Sc2336::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us)
            .await
            .map(u32::from)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Sc2336<I> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        (self.mode_info.min_vts(), VTS_MAX)
    }

    fn current_vts(&self) -> u16 {
        self.vts
    }

    fn frame_period_us(&self) -> u32 {
        Sc2336::frame_period_us(self)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        self.mode_info.vts_for_target_period_us(target_period_us)
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Sc2336::set_vts_async(self, vts).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_and_exposure_math_matches_exact_formulas() {
        let info = Mode::Hd1080pRaw10.info();
        assert_eq!(info.frame_rate_hz_x10(1125), 300); // 74.25M / (2200 * 1125) = 30.0 fps
        assert_eq!(info.vts_for_fps_x10(300), Some(1125));
        assert_eq!(info.vts_for_fps_x10(150), Some(2250));
        assert_eq!(info.vts_for_fps_x10(0), None);

        // 10 ms at 74.25 MHz / 2200 px/line = 337.5 -> 338 lines.
        assert_eq!(info.exposure_us_to_lines(10_000), 338);
        assert_eq!(info.lines_to_exposure_us(338), 10_015);
        assert_eq!(info.lines_to_exposure_us(1125), 33_333);

        // 720p mode: 37.125 MHz / (1650 * 750) = 30.0 fps.
        let hd720 = Mode::Hd720pRaw10.info();
        assert_eq!(hd720.frame_rate_hz_x10(750), 300);
        assert_eq!(hd720.lines_to_exposure_us(750), 33_333);
        assert_eq!(info.frame_period_us(1125), 33_333);
        assert_eq!(hd720.frame_period_us(750), 33_333);
    }

    #[test]
    fn budget_capped_exposure_respects_guard_and_hw_margin() {
        for mode in [Mode::Hd1080pRaw10, Mode::Hd720pRaw10, Mode::Vga640x480Raw10] {
            let info = mode.info();
            let frame_us = info.frame_period_us(info.vts);
            assert!(frame_us > 33_000);

            // Guard of 500 us leaves at least 500 us of vblank headroom.
            let max_us = info.max_exposure_us(info.vts, 500);
            assert!(max_us <= frame_us - 500);
            assert!(max_us >= frame_us - 600);

            // Huge request caps to hw_max with 0 guard, and to budget with guard.
            let lines_no_guard = info.budget_capped_exposure_lines(info.vts, u32::MAX, 0);
            assert_eq!(lines_no_guard, info.vts - EXPOSURE_MARGIN);
            let lines_guarded = info.budget_capped_exposure_lines(info.vts, u32::MAX, 1_000);
            assert!(info.lines_to_exposure_us(lines_guarded) <= frame_us - 1_000);

            // Guard exceeding frame period floors cleanly at EXPOSURE_MIN.
            assert_eq!(
                info.budget_capped_exposure_lines(info.vts, 10_000, frame_us + 500),
                EXPOSURE_MIN
            );
            // Small desired exposure within budget passes through unchanged.
            let small = info.budget_capped_exposure_lines(info.vts, 5_000, 500);
            assert_eq!(small, info.exposure_us_to_lines(5_000));
        }
    }

    #[test]
    fn gain_curve_is_monotonic_and_covers_all_octaves() {
        assert_eq!(gain_q8_to_regs(0), GainRegs::UNITY);
        assert_eq!(gain_q8_to_regs(256), GainRegs::UNITY);
        assert_eq!(gain_q8_to_regs(256).to_q8(), 256);

        let expected_octaves = [
            (256u16, 0x00u8, 0x00u8, 0x80u8),
            (512, 0x08, 0x00, 0x80),
            (1024, 0x09, 0x00, 0x80),
            (2048, 0x0B, 0x00, 0x80),
            (4096, 0x0F, 0x00, 0x80),
            (8192, 0x1F, 0x00, 0x80),
            (16384, 0x1F, 0x01, 0x80),
            (32768, 0x1F, 0x03, 0x80),
        ];
        for (q8, ana, dig, fine) in expected_octaves {
            let regs = gain_q8_to_regs(q8);
            assert_eq!(
                regs,
                GainRegs {
                    ana_gain: ana,
                    dig_gain: dig,
                    dig_fine_gain: fine,
                },
                "q8={q8}"
            );
            assert_eq!(regs.to_q8(), q8);
        }

        let mut prev = 0u16;
        for q8 in (256..=65000).step_by(37) {
            let applied = gain_q8_to_regs(q8).to_q8();
            assert!(
                applied >= prev,
                "non-monotonic at q8={q8}: {applied} < {prev}"
            );
            prev = applied;
        }
    }

    #[test]
    fn exposure_half_line_packing_round_trips() {
        for half_lines in [4u16, 16, 675, 2238, 0x7FFF, 0xFFFF] {
            let regs = pack_exposure_half_lines(half_lines);
            assert_eq!(regs[0] & 0xF0, 0);
            assert_eq!(regs[2] & 0x0F, 0);
            assert_eq!(unpack_exposure_half_lines(regs), half_lines);
        }
    }
}
