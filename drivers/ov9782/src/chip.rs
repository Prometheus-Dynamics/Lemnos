//! The chip: its registers, the mode table and the one path that writes a register.
//!
//! Provenance: the register addresses, values, modes and control arithmetic here are interface
//! facts about the sensor. They were transcribed from the reference driver data on the `dev` branch
//! (`kernel-modules/lemnos-ov9782`, a table of facts only) and checked against the chip's register
//! map. The code is this crate's own. Where this file differs from the `dev` tables on purpose it
//! says so at the row concerned.

#[cfg(feature = "async")]
use lemnos_contract_camera_sensor::{
    AsyncBudgetCappedExposure, AsyncCameraControl, AsyncFrameRateVtsControl,
};
use lemnos_contract_camera_sensor::{
    BayerOrder, BudgetCappedExposure, CameraControl, EmbeddedData, FrameRateVtsControl, GainLaw,
    GainRange, LinkConfig, Mode, Rect, SensorInfo, fps_milli_of,
};
pub use lemnos_contract_camera_sensor::{
    MipiTimingError, MipiTimingMetrics, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};
use lemnos_core::{Result, Status, status_of};
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::{Error as I2cError, I2c};

/// The 7-bit I2C address of the sensor at its default SCCB id.
pub const DEFAULT_ADDRESS: u8 = 0x60;

/// Starts programming the OTP memory, which cannot be undone. Never written by this driver.
pub const OTP_PROGRAM: u16 = 0x3d80;

/// Chip id: two bytes, most significant first.
pub const CHIP_ID: u16 = 0x300a;
/// The chip ids accepted. The first is the part's own id; the second is the id the reference
/// driver also accepts for this part, and the one the register map lists as the reset value.
pub const CHIP_IDS: [u16; 2] = [0x9782, 0x9281];

pub const MODE_SELECT: u16 = 0x0100;
pub const STANDBY: u8 = 0x00;
pub const STREAMING: u8 = 0x01;

/// Software reset: writing [`SOFT_RESET_CMD`] resets all registers to their power-on defaults and
/// leaves the sensor in standby. The chip needs 5 ms ([`crate::SOFT_RESET_NS`]) to settle before
/// the next register write.
pub const SOFT_RESET: u16 = 0x0103;
pub const SOFT_RESET_CMD: u8 = 0x01;

pub const PLL2_MULTIPLIER: u16 = 0x030d;
pub const ANA_CORE_2: u16 = 0x3662;

/// Exposure: 20 bits across three registers, in sixteenths of a line.
pub const EXPOSURE: u16 = 0x3500;
pub const ANALOGUE_GAIN: u16 = 0x3509;

/// The group access register. Writes between `GROUP_HOLD_START` and `GROUP_HOLD_END` are captured,
/// and take effect together on `GROUP_LAUNCH`.
pub const GROUP_ACCESS: u16 = 0x3208;
/// Group 0: start capturing.
pub const GROUP_HOLD_START: u8 = 0x00;
/// Group 0: stop capturing.
pub const GROUP_HOLD_END: u8 = 0x10;
/// Group 0: apply the group at the next vertical blanking.
pub const GROUP_LAUNCH: u8 = 0xa0;

/// Line length register, in two pixel clocks per step.
pub const LINE_LENGTH: u16 = 0x380c;
/// Frame length register, in lines.
pub const FRAME_LENGTH: u16 = 0x380e;

pub const FORMAT1: u16 = 0x3820;
pub const FORMAT2: u16 = 0x3821;
/// The flip (vertical) and mirror (horizontal) bit in `FORMAT1` and `FORMAT2`.
pub const FLIP_BIT: u8 = 0x04;

/// Digital binning control.
pub const DIGITAL_BINNING: u16 = 0x3837;

/// Number of frames the frame-control block masks after streaming starts.
pub const FRAME_OFF_COUNT: u16 = 0x4242;
/// Frames masked at the sensor on each start.
pub const FIRST_FRAMES_MASKED: u8 = 1;

pub const MIPI_CTRL00: u16 = 0x4800;
/// Gate the clock lane between lines.
pub const GATED_CLOCK: u8 = 0x20;

/// Test pattern control.
pub const TEST_PATTERN: u16 = 0x5e00;
/// `TEST_PATTERN` values; code `n` is `TEST_PATTERNS[n - 1]`. Bit 7 enables, bits 3..2 are the bar
/// style and bits 1..0 the kind.
pub const TEST_PATTERNS: [u8; 7] = [
    0x80, // Colour bars.
    0x84, // Colour bars darkening top to bottom.
    0x88, // Colour bars darkening right to left.
    0x8c, // Colour bars darkening bottom to top.
    0x81, // Random data.
    0x82, // Squares.
    0x83, // Black.
];

/// Lines of the frame an exposure may not reach.
pub const EXPOSURE_MARGIN: u32 = 25;
/// Bits of fraction in an exposure.
pub const EXPOSURE_FRACTION_BITS: u8 = 4;
/// Shortest exposure: one line.
pub const EXPOSURE_MIN: u32 = 1 << EXPOSURE_FRACTION_BITS;
/// Analogue gain codes, with the low four bits the fraction: `0x10` is a gain of one, so the code
/// is sixteenths of a gain and the law is linear: gain = code / 0x10. Register `0x3509` takes one
/// byte, so the codes run to `0xff` (just under sixteen). Written in the register's own units; the
/// same table gives the reference settings' gains.
pub const ANALOGUE_GAIN_RANGE: GainRange = GainRange {
    min: 0x10,
    max: 0xff,
    unity: 0x10,
    step: 1,
    law: GainLaw::Linear,
};

/// The OV9782 has no embedded data lines in its mode table: no register in this file turns them
/// on, and no frame layout is described. A frame carries no register values.
pub const EMBEDDED_DATA: EmbeddedData = EmbeddedData::None;
/// Exposure in lines after `select_mode`, from the reference settings.
pub const DEFAULT_EXPOSURE_LINES: u32 = 642;
/// Longest frame beyond the height, in lines.
const VBLANK_MAX: u32 = 51_540;
/// Frame length beyond the height after `select_mode`, in lines.
pub const DEFAULT_VBLANK: u32 = 1022;

/// The pixel array: active pixels plus eight dummy rows and columns on each edge.
pub const ARRAY_WIDTH: u32 = 1296;
pub const ARRAY_HEIGHT: u32 = 816;

const LANES: u8 = 2;
const LINK_RATE_MBPS: u32 = 800;
/// Line length register values: the register's unit is one system clock.
const LINE_LENGTH_CONTINUOUS: u32 = 728;
const LINE_LENGTH_GATED: u32 = 765;

/// The colour order at the top-left of every mode's window. With no flips this is the
/// colour-filter layout at the (8, 8) window origin. It is taken to hold under mirror and flip
/// too, because `0x5e10` bits 5:4 default to on (first pixel kept in its unflipped position);
/// untested on board.
pub const BAYER: BayerOrder = BayerOrder::Bggr;

/// Everything `select_mode` chooses that depends on bit depth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    pub bit_depth: u8,
    /// CSI-2 data type code.
    data_type: u8,
    /// PLL2 multiplier: the system clock is `24 MHz / 3 * multiplier / 8`.
    pub pll2_multiplier: u8,
    pub ana_core_2: u8,
    sys_clk_hz: u64,
    /// The link's pixel rate: lane rate × lanes / bits per pixel.
    pixel_rate_hz: u64,
    black_level: u16,
}

/// 10-bit: 80 MHz system clock.
const RAW10: Depth = Depth {
    bit_depth: 10,
    data_type: 0x2b,
    pll2_multiplier: 0x50,
    ana_core_2: 0x05,
    sys_clk_hz: 80_000_000,
    pixel_rate_hz: 160_000_000,
    black_level: 64,
};

/// 8-bit: 96 MHz system clock.
const RAW8: Depth = Depth {
    bit_depth: 8,
    data_type: 0x2a,
    pll2_multiplier: 0x60,
    ana_core_2: 0x07,
    sys_clk_hz: 96_000_000,
    pixel_rate_hz: 200_000_000,
    black_level: 16,
};

/// A read window of the array, and the registers that make it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub width: u16,
    pub height: u16,
    /// Array pixels per output pixel across and down: 1, or 2 for a 2x2 subsample.
    pub binning: u8,
    /// Array start and end column and row (inclusive), including the dummy rows and columns.
    pub array: [u16; 4],
    /// Window offset into the array read, in output pixels.
    pub offset: (u16, u16),
    pub x_inc: u8,
    pub y_inc: u8,
    /// `FORMAT1` with its flip bit clear.
    pub format1: u8,
    /// `FORMAT2` with its mirror bit clear.
    pub format2: u8,
    /// `DIGITAL_BINNING`.
    pub digital_binning: u8,
    /// Analogue control register 0x3778.
    pub analog: u8,
    pub blc: Blc,
    /// Vertical blanking the mode needs, in lines.
    pub vblank_min: u32,
}

/// Black-level calibration register values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blc {
    pub target: u8,
    pub up: (u8, u8),
    pub down: (u8, u8),
    pub read_4507: u8,
    pub read_4509: u8,
}

/// Registers written the same way in every mode, in the order the reference settings write them.
pub const COMMON: &[(u16, u8)] = &[
    (0x0302, 0x32),
    (0x030e, 0x02),
    (0x3001, 0x00),
    (0x3004, 0x00),
    (0x3005, 0x00),
    (0x3006, 0x04),
    (0x3011, 0x0a),
    (0x3013, 0x18),
    (0x301c, 0xf0),
    (0x3022, 0x01),
    (0x3030, 0x10),
    (0x3039, 0x32),
    (0x303a, 0x00),
    (0x3503, 0x08),
    (0x3505, 0x8c),
    (0x3507, 0x03),
    (0x3508, 0x00),
    (0x3610, 0x80),
    (0x3611, 0xa0),
    (0x3620, 0x6e),
    (0x3632, 0x56),
    (0x3633, 0x78),
    (0x3666, 0x00),
    (0x366f, 0x5a),
    (0x3680, 0x84),
    (0x3712, 0x80),
    (0x372d, 0x22),
    (0x3731, 0x80),
    (0x3732, 0x30),
    (0x377d, 0x22),
    (0x3788, 0x02),
    (0x3789, 0xa4),
    (0x378a, 0x00),
    (0x378b, 0x4a),
    (0x3799, 0x20),
    (0x3881, 0x42),
    (0x38a8, 0x02),
    (0x38a9, 0x80),
    (0x38b1, 0x00),
    (0x38c4, 0x00),
    (0x38c5, 0xc0),
    (0x38c6, 0x04),
    (0x38c7, 0x80),
    (0x3920, 0xff),
    (0x4010, 0x40),
    (0x4043, 0x40),
    (0x4307, 0x30),
    (0x4317, 0x00),
    (0x4501, 0x00),
    (0x450a, 0x08),
    (0x4601, 0x04),
    (0x470f, 0x00),
    (0x4f07, 0x00),
    (0x5000, 0x9f),
    (0x5001, 0x00),
    (0x5d00, 0x07),
    (0x5d01, 0x00),
    (0x0101, 0x01),
    (0x1000, 0x03),
    (0x5a08, 0x84),
];

/// Bayer-balanced 8-line optical-black BLC configuration for 1:1 vertical readout (`y_inc = 0x11`,
/// proven clean across gain changes on the reference board in `WINDOW_800` and `WINDOW_720`).
const BLC_CLEAN: Blc = Blc {
    target: 0x40,
    up: (0x04, 0x0b),
    down: (0x00, 0x07),
    read_4507: 0x00,
    read_4509: 0x00,
};

/// Bayer-balanced 4-line optical-black BLC configuration for 2x vertically subsampled readout
/// (`y_inc = 0x31` in `WINDOW_400`).
///
/// Under 2x vertical subsampling, the physical OB rows are also subsampled 2x (6 upper OB lines
/// `0..=5`, 4 lower OB lines `0..=3`), so `BLC_CLEAN`'s 8-line OB window under-counts the dark
/// pedestal and lifts the black floor. Keeping `0x3778 = 0x00`, `0x4507 = 0x00` and
/// `0x4509 = 0x00` eliminates the 2x2 Bayer checkerboard on gain changes (`0x4509 = 0x80` caused
/// gain-scaling 2x2 checkerboard on the reference board), while the 4-line OB window
/// `(0x02..=0x05, 0x00..=0x03)` keeps both OB bounds inside the subsampled OB array and aligned to
/// whole Bayer row pairs so the dark pedestal settles at `0x40`.
const BLC_SUBSAMPLED: Blc = Blc {
    target: 0x40,
    up: (0x02, 0x05),
    down: (0x00, 0x03),
    read_4507: 0x00,
    read_4509: 0x00,
};

/// 1280x800: the whole active array.
const WINDOW_800: Window = Window {
    width: 1280,
    height: 800,
    binning: 1,
    array: [0x000, 0x000, 0x50f, 0x32f],
    offset: (8, 8),
    x_inc: 0x11,
    y_inc: 0x11,
    format1: 0x40,
    format2: 0x00,
    digital_binning: 0x00,
    analog: 0x00,
    blc: BLC_CLEAN,
    vblank_min: 110,
};

/// 1280x720: the array crop is the top 720 lines of the active array, not a centred crop.
///
/// Differs from the reference table on purpose: uses [`BLC_CLEAN`] (8-line OB, `0x4509 = 0x00`)
/// and `vblank_min = 90` (683 us at 96 MHz RAW8, 819 us at 80 MHz RAW10) instead of `vblank_min =
/// 41` (311 us at 96 MHz), which wedged the sensor on gain changes at maximum frame rate on the
/// reference board.
const WINDOW_720: Window = Window {
    width: 1280,
    height: 720,
    binning: 1,
    array: [0x000, 0x000, 0x50f, 0x2df],
    offset: (8, 8),
    x_inc: 0x11,
    y_inc: 0x11,
    // The reference table has the flip and mirror bits set here (0x3c, 0x84). They are controlled
    // through `set_flips`, so the table keeps them clear.
    format1: 0x38,
    format2: 0x80,
    digital_binning: 0x00,
    analog: 0x00,
    blc: BLC_CLEAN,
    vblank_min: 90,
};

/// 640x400: a 2x2 subsample of the whole active array that keeps the Bayer pattern.
///
/// Both increments are `0x31`: of each four columns and four rows, two adjacent ones are read and
/// two skipped, so every output 2x2 is one colour-filter quad. No binning is on: `format1` and
/// `format2` have their binning bits clear and the digital binning control is 0. Binning combined
/// columns or rows across colour-filter sites, which mixed colours on a colour sensor. Differs from
/// the reference 640x400 table, whose row increment `0x22` kept only same-colour rows: clears its
/// monochrome-binning `0x3778 = 0x10`, `0x4507 = 0x03` and `0x4509 = 0x80` to `0x00` (eliminating
/// the 2x2 Bayer checkerboard on gain changes), keeps its 2x-subsampled 4-line OB window via
/// [`BLC_SUBSAMPLED`] so the dark pedestal settles at `0x40`, and raises `vblank_min` from `22` to
/// `90` lines.
const WINDOW_400: Window = Window {
    width: 640,
    height: 400,
    binning: 2,
    array: [0x000, 0x000, 0x50f, 0x32f],
    offset: (4, 4),
    x_inc: 0x31,
    y_inc: 0x31,
    format1: 0x60,
    format2: 0x00,
    digital_binning: 0x00,
    analog: 0x00,
    blc: BLC_SUBSAMPLED,
    vblank_min: 90,
};

/// One way the sensor can run: a window at a bit depth. Mode `n` is `MODES[n]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeEntry {
    pub window: Window,
    pub depth: Depth,
    /// Whether the sensor sends frames by itself in this mode, one every frame period. A mode
    /// where frames come only on demand (an external trigger, a strobe input, a snapshot) sets this
    /// false, and the driver then never judges silence in it: silence is what that mode does
    /// between triggers. Every mode of the table runs free, because the driver writes no
    /// register that makes the sensor wait for a trigger.
    pub free_running: bool,
}

/// The modes, in the order `select_mode` numbers them.
pub const MODES: [ModeEntry; 6] = [
    ModeEntry {
        window: WINDOW_800,
        depth: RAW10,
        free_running: true,
    },
    ModeEntry {
        window: WINDOW_800,
        depth: RAW8,
        free_running: true,
    },
    ModeEntry {
        window: WINDOW_720,
        depth: RAW10,
        free_running: true,
    },
    ModeEntry {
        window: WINDOW_720,
        depth: RAW8,
        free_running: true,
    },
    ModeEntry {
        window: WINDOW_400,
        depth: RAW10,
        free_running: true,
    },
    ModeEntry {
        window: WINDOW_400,
        depth: RAW8,
        free_running: true,
    },
];

/// The global line, `G`, in system clocks: the registers 0x382C/D (`hts_global_tx`) at their reset value
/// 0x05B0. The sensor spends one line of this length in every frame: its frame period is `(VTS - 1) x HTS
/// + G` system clocks, not `VTS x HTS`. The driver never writes 0x382C/D (no table or control touches them),
/// so `G` is this reset default; a driver that programmed another value would pass it to
/// [`ModeEntry::describe_with_global_line`]. Measured, not read from the datasheet: the frame period at
/// seven frame lengths on a board, and a write of 0x382C/D from 1456 to 1536 that moved the period by 80
/// system clocks (testing/board-runs/F2h3.md). The sensor uses it whatever bit 2 of 0x382E reads (0 on that
/// board), so nothing here depends on that bit. In the continuous-clock mode HTS is 728 and `G` is twice it:
/// the frame is `VTS + 1` lines of HTS.
pub const GLOBAL_LINE_DEFAULT: u64 = 1456;

/// The line length register for this clock mode.
pub const fn line_length(continuous_clock: bool) -> u32 {
    if continuous_clock {
        LINE_LENGTH_CONTINUOUS
    } else {
        LINE_LENGTH_GATED
    }
}

impl ModeEntry {
    /// Shortest frame in lines.
    pub const fn frame_length_min(&self) -> u32 {
        self.window.height as u32 + self.window.vblank_min
    }

    /// Longest frame in lines.
    pub const fn frame_length_max(&self) -> u32 {
        self.window.height as u32 + VBLANK_MAX
    }

    /// Frame length after `select_mode`.
    pub const fn frame_length_default(&self) -> u32 {
        self.window.height as u32 + DEFAULT_VBLANK
    }

    /// The part of the array this mode reads.
    pub const fn crop(&self) -> Rect {
        let w = self.window;
        let binning = w.binning as u32;
        Rect {
            x: w.array[0] as u32 + w.offset.0 as u32 * binning,
            y: w.array[1] as u32 + w.offset.1 as u32 * binning,
            width: w.width as u32 * binning,
            height: w.height as u32 * binning,
        }
    }

    /// The whole description of the mode, in the contract's units, with the global line at its reset
    /// value ([`GLOBAL_LINE_DEFAULT`]).
    pub fn describe(&self, continuous_clock: bool) -> Mode {
        self.describe_with_global_line(continuous_clock, GLOBAL_LINE_DEFAULT)
    }

    /// The description of the mode with the global line `global_line` system clocks long (what is in
    /// registers 0x382C/D). The frame period is `(N - 1) x HTS + G` system clocks, which the contract
    /// states as `N x line_time_ps + frame_offset_ps` with the offset `G - HTS` system clocks in
    /// picoseconds; `max_fps_milli` is the rate at the shortest frame, on that same period.
    pub fn describe_with_global_line(&self, continuous_clock: bool, global_line: u64) -> Mode {
        let line_length_reg = u64::from(line_length(continuous_clock));
        let line_time_ps = (line_length_reg * 1_000_000_000_000 / self.depth.sys_clk_hz) as u32;
        // Exact: the line length times the active lines, over the clock, before any rounding.
        let readout_ps = line_length_reg * u64::from(self.window.height) * 1_000_000_000_000
            / self.depth.sys_clk_hz;
        let frame_length_min = self.frame_length_min();
        // `G` less one line of HTS, in picoseconds (negative when `G` is shorter than a line: the
        // contract's offset is unsigned, so such a frame is reported with no offset).
        let frame_offset_ps =
            global_line.saturating_sub(line_length_reg) * 1_000_000_000_000 / self.depth.sys_clk_hz;
        Mode {
            link: LinkConfig {
                lanes: LANES,
                virtual_channel: 0,
                data_type: self.depth.data_type,
                bit_depth: self.depth.bit_depth,
                continuous_clock,
                width: self.window.width.into(),
                height: self.window.height.into(),
                pixel_rate_hz: self.depth.pixel_rate_hz,
                link_rate_mbps: LINK_RATE_MBPS,
            },
            bayer: BAYER,
            max_fps_milli: fps_milli_of(line_time_ps, frame_offset_ps, frame_length_min)
                .unwrap_or(0),
            line_time_ps,
            line_length: (line_length_reg * 2) as u32,
            frame_length_min,
            frame_length_max: self.frame_length_max(),
            exposure_min: EXPOSURE_MIN,
            exposure_margin: EXPOSURE_MARGIN,
            exposure_fraction_bits: EXPOSURE_FRACTION_BITS,
            analogue_gain: ANALOGUE_GAIN_RANGE,
            digital_gain: GainRange::default(),
            crop: self.crop(),
            binning_x: self.window.binning,
            binning_y: self.window.binning,
            black_level: self.depth.black_level,
            drop_frames: 0,
            // One group carries all three, so they land on one frame: a group whose launch completes
            // in frame F is latched at the start of F + 1 and shows on F + 2 (testing/board-runs/D10.md).
            exposure_delay: 2,
            gain_delay: 2,
            frame_length_delay: 2,
            readout_ps,
            frame_offset_ps,
        }
    }

    /// Frame period in system clocks: `(frame_length - 1) * HTS + GLOBAL_LINE_DEFAULT`.
    pub const fn frame_period_clks(&self, frame_length: u32, continuous_clock: bool) -> u64 {
        let hts = line_length(continuous_clock) as u64;
        (frame_length.saturating_sub(1) as u64) * hts + GLOBAL_LINE_DEFAULT
    }

    /// Pure-integer frame rate in tenths of a hertz (`Hz * 10`, e.g. `1206` = `120.6 fps`) at
    /// `frame_length` lines (returns `0` if `frame_length == 0`).
    pub const fn frame_rate_hz_x10(&self, frame_length: u32, continuous_clock: bool) -> u32 {
        if frame_length == 0 {
            return 0;
        }
        let period = self.frame_period_clks(frame_length, continuous_clock);
        let num = self.depth.sys_clk_mhz() * 10_000_000;
        if period > (num as u64) * 2 {
            return 0;
        }
        let p32 = period as u32;
        (num + p32 / 2) / p32
    }

    /// Maximum achievable frame rate in tenths of a hertz (`Hz * 10`) at `frame_length_min()`.
    pub const fn max_fps_x10(&self, continuous_clock: bool) -> u32 {
        self.frame_rate_hz_x10(self.frame_length_min(), continuous_clock)
    }

    /// Pure-integer frame length (lines) needed to hit `fps_x10` (`Hz * 10`), rounded to the
    /// nearest line and clamped to `[frame_length_min(), frame_length_max()]`. Returns `None` if
    /// `fps_x10 == 0`.
    pub const fn frame_length_for_fps_x10(
        &self,
        fps_x10: u32,
        continuous_clock: bool,
    ) -> Option<u32> {
        if fps_x10 == 0 {
            return None;
        }
        let hts = line_length(continuous_clock);
        let num = self.depth.sys_clk_mhz() * 10_000_000;
        let target_clks = if fps_x10 > num * 2 {
            0
        } else {
            (num + fps_x10 / 2) / fps_x10
        };
        let global_line = GLOBAL_LINE_DEFAULT as u32;
        let lines = if target_clks <= global_line {
            1
        } else {
            1 + (target_clks - global_line + hts / 2) / hts
        };
        let min = self.frame_length_min();
        let max = self.frame_length_max();
        if lines < min {
            Some(min)
        } else if lines > max {
            Some(max)
        } else {
            Some(lines)
        }
    }

    /// Pure-integer conversion from exposure time in microseconds to OV9782 raw exposure units
    /// (sixteenths of a line, clamped to `>= EXPOSURE_MIN`).
    pub const fn exposure_us_to_raw(&self, exposure_us: u32, continuous_clock: bool) -> u32 {
        // Cancel the 1_000_000 factor from `sys_clk_hz` (80 MHz / 96 MHz) so arithmetic stays
        // in 32-bit chunked division with zero `__udivti3` / `__udivdi3` helpers on 32-bit MCUs.
        let hts = line_length(continuous_clock) as u16;
        let num = (exposure_us as u64) * (self.depth.sys_clk_mhz() as u64) * 16;
        let raw = div_u64_by_u16(num + (hts as u64) / 2, hts);
        if raw < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if raw > 0x000F_FFFF {
            0x000F_FFFF
        } else {
            raw as u32
        }
    }

    /// Pure-integer conversion from OV9782 raw exposure units (sixteenths of a line) to
    /// microseconds.
    pub const fn raw_to_exposure_us(&self, raw: u32, continuous_clock: bool) -> u32 {
        let hts = line_length(continuous_clock) as u64;
        let denom = 16 * (self.depth.sys_clk_mhz() as u16);
        let num = (raw as u64) * hts;
        let us = div_u64_by_u16(num + (denom as u64) / 2, denom);
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame period in microseconds for a given `frame_length` in lines (returns `0`
    /// if `frame_length == 0`).
    pub const fn frame_period_us(&self, frame_length: u32, continuous_clock: bool) -> u32 {
        if frame_length == 0 {
            return 0;
        }
        let clks = self.frame_period_clks(frame_length, continuous_clock);
        let mhz = self.depth.sys_clk_mhz() as u16;
        let us = div_u64_by_u16(clks.saturating_add((mhz as u64) / 2), mhz);
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer `VTS` (frame length in lines) needed to hit `target_period_us` microseconds,
    /// rounded to the nearest line and clamped to `[frame_length_min(), min(frame_length_max(), u16::MAX)]`.
    pub const fn vts_for_target_period_us(
        &self,
        target_period_us: u32,
        continuous_clock: bool,
    ) -> u16 {
        let hts = line_length(continuous_clock) as u16;
        let target_clks = (target_period_us as u64) * (self.depth.sys_clk_mhz() as u64);
        let global_line = GLOBAL_LINE_DEFAULT;
        let lines = if target_clks <= global_line {
            1u64
        } else {
            1u64.saturating_add(div_u64_by_u16(
                (target_clks - global_line).saturating_add((hts as u64) / 2),
                hts,
            ))
        };
        let min = self.frame_length_min() as u64;
        let max_raw = self.frame_length_max() as u64;
        let max = if max_raw > u16::MAX as u64 {
            u16::MAX as u64
        } else {
            max_raw
        };
        if lines < min {
            min as u16
        } else if lines > max {
            max as u16
        } else {
            lines as u16
        }
    }

    /// Computes raw exposure (sixteenths of a line) for `desired_us`, strictly capped inside the
    /// active `frame_length` period minus `vblank_guard_us` and the OV9782
    /// `frame_length - EXPOSURE_MARGIN` hardware margin.
    ///
    /// Guarantees the returned raw exposure is in
    /// `EXPOSURE_MIN..=max(exposure_max(frame_length), EXPOSURE_MIN)` and never stretches frame
    /// duration during high-FPS auto-exposure updates.
    pub const fn budget_capped_exposure_raw(
        &self,
        frame_length: u32,
        continuous_clock: bool,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> u32 {
        let hw_raw = exposure_max(frame_length);
        let hw_clamped = if hw_raw > 0x000F_FFFF {
            0x000F_FFFF
        } else {
            hw_raw
        };
        let hw_max = if hw_clamped < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            hw_clamped
        };
        let frame_us = self.frame_period_us(frame_length, continuous_clock);
        let budget_us = frame_us.saturating_sub(vblank_guard_us);
        let capped_us = if desired_us < budget_us {
            desired_us
        } else {
            budget_us
        };
        let mut raw = self.exposure_us_to_raw(capped_us, continuous_clock);
        if raw > hw_max {
            raw = hw_max;
        }
        while raw > EXPOSURE_MIN && self.raw_to_exposure_us(raw, continuous_clock) > budget_us {
            raw -= 1;
        }
        if raw < EXPOSURE_MIN {
            EXPOSURE_MIN
        } else {
            raw
        }
    }

    /// Maximum safe exposure in microseconds that fits within `frame_length` minus
    /// `vblank_guard_us` and the hardware `frame_length - EXPOSURE_MARGIN` margin.
    pub const fn max_exposure_us(
        &self,
        frame_length: u32,
        continuous_clock: bool,
        vblank_guard_us: u32,
    ) -> u32 {
        let raw = self.budget_capped_exposure_raw(
            frame_length,
            continuous_clock,
            u32::MAX,
            vblank_guard_us,
        );
        self.raw_to_exposure_us(raw, continuous_clock)
    }
}

const _: () = {
    let mut i = 0usize;
    while i < MODES.len() {
        let m = &MODES[i];
        let vts_min = m.frame_length_min();
        let vts_def = m.frame_length_default();
        assert!(m.frame_period_us(vts_min, true) > 3_000);
        assert!(m.frame_period_us(vts_min, false) > 3_000);
        assert!(m.max_exposure_us(vts_min, true, 500) <= m.frame_period_us(vts_min, true) - 500);
        assert!(m.max_exposure_us(vts_min, false, 500) <= m.frame_period_us(vts_min, false) - 500);
        assert!(m.budget_capped_exposure_raw(vts_min, true, u32::MAX, 0) <= exposure_max(vts_min));
        assert!(m.max_exposure_us(vts_def, true, 500) <= m.frame_period_us(vts_def, true) - 500);
        assert!(m.budget_capped_exposure_raw(vts_def, false, u32::MAX, 0) <= exposure_max(vts_def));
        i += 1;
    }
};

impl Depth {
    /// System clock in MHz (`80` for RAW10, `96` for RAW8).
    const fn sys_clk_mhz(&self) -> u32 {
        if self.bit_depth == 8 { 96 } else { 80 }
    }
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

/// Converts a Q8.8 fixed-point gain (`256` = `1.0x`, `512` = `2.0x`) to the OV9782 linear Q4.4
/// analogue gain code (`0x10..=0xFF`, where `0x10` = `1.0x`).
pub const fn gain_q8_to_code(gain_q8: u16) -> u8 {
    let code = (gain_q8 as u32 + 8) >> 4;
    if code < ANALOGUE_GAIN_RANGE.min {
        ANALOGUE_GAIN_RANGE.min as u8
    } else if code > ANALOGUE_GAIN_RANGE.max {
        ANALOGUE_GAIN_RANGE.max as u8
    } else {
        code as u8
    }
}

/// The sensor as a whole.
pub fn sensor_info() -> SensorInfo {
    SensorInfo {
        modes: MODES.len() as u16,
        array_width: ARRAY_WIDTH,
        array_height: ARRAY_HEIGHT,
        test_patterns: TEST_PATTERNS.len() as u16,
        embedded_data: EMBEDDED_DATA,
    }
}

/// The largest exposure `frame_length` allows.
pub const fn exposure_max(frame_length: u32) -> u32 {
    (frame_length.saturating_sub(EXPOSURE_MARGIN)) << EXPOSURE_FRACTION_BITS
}

/// The one way to write a register: 16-bit address, one data byte, one transaction. Refuses
/// [`OTP_PROGRAM`] so no sequence, table or future caller can reach it.
pub fn write<B: I2c>(bus: &mut B, address: u8, register: u16, value: u8) -> Result<()> {
    if register == OTP_PROGRAM {
        return Err(Status::NOT_PERMITTED);
    }
    let [high, low] = register.to_be_bytes();
    bus.write(address, &[high, low, value]).map_err(i2c_status)
}

/// Reads two consecutive registers, most significant first.
/// The bind's one ID read: the chip ID register, or the bus fault's kind. Nothing is written.
pub fn read_id<B: I2c>(bus: &mut B, address: u8) -> core::result::Result<u16, ErrorKind> {
    let mut value = [0; 2];
    bus.write_read(address, &CHIP_ID.to_be_bytes(), &mut value)
        .map_err(|err| ErrorKind::from_i2c(err.kind()))?;
    Ok(u16::from_be_bytes(value))
}

pub fn read_u16<B: I2c>(bus: &mut B, address: u8, register: u16) -> Result<u16> {
    let mut value = [0; 2];
    bus.write_read(address, &register.to_be_bytes(), &mut value)
        .map_err(i2c_status)?;
    Ok(u16::from_be_bytes(value))
}

fn i2c_status<E: I2cError>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

/// Standalone `#![no_std]` OV9782 global-shutter camera driver owning an `embedded-hal` I2C bus
/// (blocking or async).
///
/// Shares the exact verified register tables, mode descriptors, and `OTP_PROGRAM` write guard
/// with the `lemnosd` daemon driver in the crate root.
#[derive(Debug)]
pub struct Ov9782I2c<B> {
    bus: B,
    address: u8,
    continuous_clock: bool,
    mode_index: Option<usize>,
    frame_length: u32,
    exposure: u32,
    analogue_gain: u8,
    flip_horizontal: bool,
    flip_vertical: bool,
    test_pattern: u8,
}

impl<B> Ov9782I2c<B> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x08..=0x77`, default [`DEFAULT_ADDRESS`]
    /// = `0x60`) without touching hardware yet.
    pub fn new(bus: B, address: u8, continuous_clock: bool) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            continuous_clock,
            mode_index: None,
            frame_length: 0,
            exposure: DEFAULT_EXPOSURE_LINES << EXPOSURE_FRACTION_BITS,
            analogue_gain: ANALOGUE_GAIN_RANGE.unity as u8,
            flip_horizontal: false,
            flip_vertical: false,
            test_pattern: 0,
        })
    }

    /// Configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Whether continuous MIPI clock mode is configured.
    pub const fn continuous_clock(&self) -> bool {
        self.continuous_clock
    }

    /// Currently configured mode entry, if [`configure_mode`](Self::configure_mode) has run.
    pub fn mode(&self) -> Option<&'static ModeEntry> {
        self.mode_index.map(|i| &MODES[i])
    }

    /// Active frame length in lines (`0` before `configure_mode`).
    pub const fn frame_length(&self) -> u32 {
        self.frame_length
    }

    /// Pure-integer active frame rate in tenths of a hertz (`Hz * 10`), if a mode is configured.
    pub fn frame_rate_hz_x10(&self) -> Option<u32> {
        self.mode()
            .map(|m| m.frame_rate_hz_x10(self.frame_length, self.continuous_clock))
    }

    /// Pure-integer active frame period in microseconds, if a mode is configured.
    pub fn frame_period_us(&self) -> Option<u32> {
        self.mode()
            .map(|m| m.frame_period_us(self.frame_length, self.continuous_clock))
    }

    /// Maximum safe exposure in microseconds that fits within the active frame period minus
    /// `vblank_guard_us` and the hardware `frame_length - EXPOSURE_MARGIN` margin, if a mode is
    /// configured.
    pub fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        self.mode()
            .map(|m| m.max_exposure_us(self.frame_length, self.continuous_clock, vblank_guard_us))
    }

    /// Borrows the underlying I2C bus.
    pub fn bus(&self) -> &B {
        &self.bus
    }

    /// Mutably borrows the underlying I2C bus.
    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    /// Consumes the driver and returns the underlying I2C bus.
    pub fn release(self) -> B {
        self.bus
    }

    fn format_regs(&self, entry: &ModeEntry) -> (u8, u8) {
        let bit = |on: bool| if on { FLIP_BIT } else { 0 };
        (
            entry.window.format1 | bit(self.flip_vertical),
            entry.window.format2 | bit(self.flip_horizontal),
        )
    }

    fn pattern_reg(pattern: u8) -> Result<u8> {
        if pattern == 0 {
            Ok(0)
        } else {
            TEST_PATTERNS
                .get(usize::from(pattern - 1))
                .copied()
                .ok_or(Status::INVALID_ARGUMENT)
        }
    }
}

impl<B> SensorTimingInfo for Ov9782I2c<B> {
    fn clock_profile(&self) -> SensorClockProfile {
        let Some(entry) = self.mode() else {
            return SensorClockProfile::ZERO;
        };
        // System clock = 24 MHz / 3 * pll2_multiplier / 8; two pixels per system clock.
        // Pixel clock = 24 MHz * pll2_multiplier / (3 * 4): 160 MHz (RAW10), 192 MHz (RAW8).
        SensorClockProfile {
            xclk_hz: 24_000_000,
            pll_mult: u16::from(entry.depth.pll2_multiplier),
            pll_prediv: 3,
            pll_sysdiv: 4,
            hts: (line_length(self.continuous_clock) * 2) as u16,
            vts: self.frame_length.min(u16::MAX as u32) as u16,
            active_height: entry.window.height,
            bpp: entry.depth.bit_depth,
            lanes: LANES,
        }
    }
}

impl<B: I2c> Ov9782I2c<B> {
    /// Non-destructively verifies that the chip ID is in [`CHIP_IDS`] (`0x9782` or `0x9281`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if !CHIP_IDS.contains(&id) {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Puts the sensor in standby and issues a software reset (`0x0103 = 0x01`).
    ///
    /// The caller must wait [`crate::SOFT_RESET_NS`] (5 ms) before calling
    /// [`configure_mode`](Self::configure_mode) or any other register write.
    pub fn soft_reset(&mut self) -> Result<()> {
        self.write_reg(MODE_SELECT, STANDBY)?;
        self.write_reg(SOFT_RESET, SOFT_RESET_CMD)
    }

    /// Probes the sensor, puts it in standby, programs `MODES[mode_index]`, and leaves it in
    /// standby ready for [`stream_on`](Self::stream_on).
    pub fn configure_mode(&mut self, mode_index: usize) -> Result<&'static ModeEntry> {
        let entry = MODES.get(mode_index).ok_or(Status::NOT_FOUND)?;
        self.probe()?;

        let frame_length = entry.frame_length_default();
        let exposure = (DEFAULT_EXPOSURE_LINES << EXPOSURE_FRACTION_BITS)
            .clamp(EXPOSURE_MIN, exposure_max(frame_length));
        let gain = ANALOGUE_GAIN_RANGE.unity as u8;

        self.write_reg(MODE_SELECT, STANDBY)?;
        self.write_reg(
            MIPI_CTRL00,
            if self.continuous_clock {
                0
            } else {
                GATED_CLOCK
            },
        )?;
        for &(register, value) in COMMON {
            self.write_reg(register, value)?;
        }

        self.write_reg(PLL2_MULTIPLIER, entry.depth.pll2_multiplier)?;
        self.write_reg(ANA_CORE_2, entry.depth.ana_core_2)?;

        let w = &entry.window;
        self.write_reg(0x3778, w.analog)?;
        self.write_multi(0x3800, w.array[0].into(), 2)?;
        self.write_multi(0x3802, w.array[1].into(), 2)?;
        self.write_multi(0x3804, w.array[2].into(), 2)?;
        self.write_multi(0x3806, w.array[3].into(), 2)?;
        self.write_multi(0x3808, w.width.into(), 2)?;
        self.write_multi(0x380a, w.height.into(), 2)?;
        self.write_multi(0x3810, w.offset.0.into(), 2)?;
        self.write_multi(0x3812, w.offset.1.into(), 2)?;
        self.write_reg(0x3814, w.x_inc)?;
        self.write_reg(0x3815, w.y_inc)?;
        let (f1, f2) = self.format_regs(entry);
        self.write_reg(FORMAT1, f1)?;
        self.write_reg(FORMAT2, f2)?;
        self.write_reg(DIGITAL_BINNING, w.digital_binning)?;
        self.write_reg(0x4003, w.blc.target)?;
        self.write_reg(0x4008, w.blc.up.0)?;
        self.write_reg(0x4009, w.blc.up.1)?;
        self.write_reg(0x400c, w.blc.down.0)?;
        self.write_reg(0x400d, w.blc.down.1)?;
        self.write_reg(0x4507, w.blc.read_4507)?;
        self.write_reg(0x4509, w.blc.read_4509)?;

        self.write_multi(LINE_LENGTH, line_length(self.continuous_clock), 2)?;
        self.write_multi(FRAME_LENGTH, frame_length, 2)?;
        self.write_multi(EXPOSURE, exposure, 3)?;
        self.write_reg(ANALOGUE_GAIN, gain)?;
        self.write_reg(FRAME_OFF_COUNT, FIRST_FRAMES_MASKED)?;
        let pat = Self::pattern_reg(self.test_pattern)?;
        self.write_reg(TEST_PATTERN, pat)?;

        self.mode_index = Some(mode_index);
        self.frame_length = frame_length;
        self.exposure = exposure;
        self.analogue_gain = gain;
        Ok(entry)
    }

    /// Starts global-shutter streaming (`MODE_SELECT = STREAMING`).
    pub fn stream_on(&mut self) -> Result<()> {
        self.write_reg(MODE_SELECT, STREAMING)
    }

    /// Stops streaming (`MODE_SELECT = STANDBY`).
    pub fn stream_off(&mut self) -> Result<()> {
        self.write_reg(MODE_SELECT, STANDBY)
    }

    /// Sets raw exposure in sixteenths of a line, clamped to `[EXPOSURE_MIN, exposure_max(vts)]`.
    pub fn set_exposure_raw(&mut self, raw: u32) -> Result<u32> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let clamped = raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        self.write_multi(EXPOSURE, clamped, 3)?;
        self.exposure = clamped;
        Ok(clamped)
    }

    /// Sets exposure in microseconds using pure integer math, returning the programmed raw
    /// sixteenths-of-a-line value.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.exposure_us_to_raw(exposure_us, self.continuous_clock);
        self.set_exposure_raw(raw)
    }

    /// Sets exposure in microseconds, strictly capped to fit inside the active frame period minus
    /// `vblank_guard_us` and the hardware `frame_length - EXPOSURE_MARGIN` margin, returning the
    /// programmed raw sixteenths-of-a-line value.
    pub fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.budget_capped_exposure_raw(
            self.frame_length,
            self.continuous_clock,
            desired_us,
            vblank_guard_us,
        );
        self.set_exposure_raw(raw)
    }

    /// Sets linear Q4.4 analogue gain code (`0x10..=0xFF`, clamped).
    pub fn set_gain_code(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(ANALOGUE_GAIN_RANGE.min as u8, ANALOGUE_GAIN_RANGE.max as u8);
        self.write_reg(ANALOGUE_GAIN, clamped)?;
        self.analogue_gain = clamped;
        Ok(clamped)
    }

    /// Sets analogue gain from Q8.8 fixed-point (`256` = `1.0x`), returning the programmed code.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u8> {
        self.set_gain_code(gain_q8_to_code(gain_q8))
    }

    /// Sets frame length (`VTS`) clamped to the active mode's bounds, pulling exposure in first if
    /// the frame is shortening so exposure never exceeds `frame_length - EXPOSURE_MARGIN`.
    pub fn set_frame_length(&mut self, lines: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let applied = lines.clamp(entry.frame_length_min(), entry.frame_length_max());
        let max_exp = exposure_max(applied);
        if self.exposure > max_exp {
            self.write_multi(EXPOSURE, max_exp, 3)?;
            self.exposure = max_exp;
        }
        self.write_multi(FRAME_LENGTH, applied, 2)?;
        self.frame_length = applied;
        Ok(applied)
    }

    /// Programs frame length to match `fps_x10` (`Hz * 10`), returning the achieved `Hz * 10`.
    pub fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let lines = entry
            .frame_length_for_fps_x10(fps_x10, self.continuous_clock)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_frame_length(lines)?;
        Ok(entry.frame_rate_hz_x10(applied, self.continuous_clock))
    }

    /// Atomically updates exposure (raw sixteenths-of-a-line) and gain code under OV9782 Group 0
    /// hold (`GROUP_HOLD_START` -> writes -> `GROUP_HOLD_END` -> `GROUP_LAUNCH`) so both latch on
    /// the exact same global-shutter frame.
    pub fn set_exposure_gain_atomic(
        &mut self,
        exposure_raw: u32,
        gain_code: u8,
    ) -> Result<(u32, u8)> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let exp = exposure_raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        let gain = gain_code.clamp(ANALOGUE_GAIN_RANGE.min as u8, ANALOGUE_GAIN_RANGE.max as u8);
        self.write_reg(GROUP_ACCESS, GROUP_HOLD_START)?;
        let body = self
            .write_multi(EXPOSURE, exp, 3)
            .and_then(|()| self.write_reg(ANALOGUE_GAIN, gain))
            .and_then(|()| self.write_reg(GROUP_ACCESS, GROUP_HOLD_END));
        if let Err(err) = body {
            let _ = self.write_reg(GROUP_ACCESS, GROUP_HOLD_END);
            return Err(err);
        }
        self.write_reg(GROUP_ACCESS, GROUP_LAUNCH)?;
        self.exposure = exp;
        self.analogue_gain = gain;
        Ok((exp, gain))
    }

    /// Updates horizontal mirror and vertical flip in `FORMAT1` / `FORMAT2`.
    pub fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        self.flip_horizontal = horizontal;
        self.flip_vertical = vertical;
        let (f1, f2) = self.format_regs(entry);
        self.write_reg(FORMAT1, f1)?;
        self.write_reg(FORMAT2, f2)
    }

    /// Enables or disables horizontal mirror in `FORMAT2`, preserving vertical flip.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(flip, self.flip_vertical)
    }

    /// Enables or disables vertical flip in `FORMAT1`, preserving horizontal mirror.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(self.flip_horizontal, flip)
    }

    /// Selects test pattern `0` (disabled) or `1..=7` ([`TEST_PATTERNS`]).
    pub fn set_test_pattern(&mut self, pattern: u8) -> Result<()> {
        let reg_val = Self::pattern_reg(pattern)?;
        self.write_reg(TEST_PATTERN, reg_val)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Writes one register via [`write`] (refuses [`OTP_PROGRAM`]).
    pub fn write_reg(&mut self, register: u16, value: u8) -> Result<()> {
        write(&mut self.bus, self.address, register, value)
    }

    fn write_multi(&mut self, register: u16, value: u32, count: u16) -> Result<()> {
        for offset in 0..count {
            let shift = 8 * u32::from(count - 1 - offset);
            self.write_reg(register + offset, (value >> shift) as u8)?;
        }
        Ok(())
    }
}

/// Async twin of [`write`] (refuses [`OTP_PROGRAM`]).
#[cfg(feature = "async")]
pub async fn write_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
    register: u16,
    value: u8,
) -> Result<()> {
    if register == OTP_PROGRAM {
        return Err(Status::NOT_PERMITTED);
    }
    let [high, low] = register.to_be_bytes();
    bus.write(address, &[high, low, value])
        .await
        .map_err(i2c_status)
}

/// Async twin of [`read_u16`].
#[cfg(feature = "async")]
pub async fn read_u16_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
    register: u16,
) -> Result<u16> {
    let mut value = [0; 2];
    bus.write_read(address, &register.to_be_bytes(), &mut value)
        .await
        .map_err(i2c_status)?;
    Ok(u16::from_be_bytes(value))
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> Ov9782I2c<B> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = read_u16_async(&mut self.bus, self.address, CHIP_ID).await?;
        if !CHIP_IDS.contains(&id) {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async(&mut self) -> Result<()> {
        self.write_reg_async(MODE_SELECT, STANDBY).await?;
        self.write_reg_async(SOFT_RESET, SOFT_RESET_CMD).await
    }

    /// Async twin of [`configure_mode`](Self::configure_mode).
    pub async fn configure_mode_async(&mut self, mode_index: usize) -> Result<&'static ModeEntry> {
        let entry = MODES.get(mode_index).ok_or(Status::NOT_FOUND)?;
        self.probe_async().await?;

        let frame_length = entry.frame_length_default();
        let exposure = (DEFAULT_EXPOSURE_LINES << EXPOSURE_FRACTION_BITS)
            .clamp(EXPOSURE_MIN, exposure_max(frame_length));
        let gain = ANALOGUE_GAIN_RANGE.unity as u8;

        self.write_reg_async(MODE_SELECT, STANDBY).await?;
        self.write_reg_async(
            MIPI_CTRL00,
            if self.continuous_clock {
                0
            } else {
                GATED_CLOCK
            },
        )
        .await?;
        for &(register, value) in COMMON {
            self.write_reg_async(register, value).await?;
        }

        self.write_reg_async(PLL2_MULTIPLIER, entry.depth.pll2_multiplier)
            .await?;
        self.write_reg_async(ANA_CORE_2, entry.depth.ana_core_2)
            .await?;

        let w = &entry.window;
        self.write_reg_async(0x3778, w.analog).await?;
        self.write_multi_async(0x3800, w.array[0].into(), 2).await?;
        self.write_multi_async(0x3802, w.array[1].into(), 2).await?;
        self.write_multi_async(0x3804, w.array[2].into(), 2).await?;
        self.write_multi_async(0x3806, w.array[3].into(), 2).await?;
        self.write_multi_async(0x3808, w.width.into(), 2).await?;
        self.write_multi_async(0x380a, w.height.into(), 2).await?;
        self.write_multi_async(0x3810, w.offset.0.into(), 2).await?;
        self.write_multi_async(0x3812, w.offset.1.into(), 2).await?;
        self.write_reg_async(0x3814, w.x_inc).await?;
        self.write_reg_async(0x3815, w.y_inc).await?;
        let (f1, f2) = self.format_regs(entry);
        self.write_reg_async(FORMAT1, f1).await?;
        self.write_reg_async(FORMAT2, f2).await?;
        self.write_reg_async(DIGITAL_BINNING, w.digital_binning)
            .await?;
        self.write_reg_async(0x4003, w.blc.target).await?;
        self.write_reg_async(0x4008, w.blc.up.0).await?;
        self.write_reg_async(0x4009, w.blc.up.1).await?;
        self.write_reg_async(0x400c, w.blc.down.0).await?;
        self.write_reg_async(0x400d, w.blc.down.1).await?;
        self.write_reg_async(0x4507, w.blc.read_4507).await?;
        self.write_reg_async(0x4509, w.blc.read_4509).await?;

        self.write_multi_async(LINE_LENGTH, line_length(self.continuous_clock), 2)
            .await?;
        self.write_multi_async(FRAME_LENGTH, frame_length, 2)
            .await?;
        self.write_multi_async(EXPOSURE, exposure, 3).await?;
        self.write_reg_async(ANALOGUE_GAIN, gain).await?;
        self.write_reg_async(FRAME_OFF_COUNT, FIRST_FRAMES_MASKED)
            .await?;
        let pat = Self::pattern_reg(self.test_pattern)?;
        self.write_reg_async(TEST_PATTERN, pat).await?;

        self.mode_index = Some(mode_index);
        self.frame_length = frame_length;
        self.exposure = exposure;
        self.analogue_gain = gain;
        Ok(entry)
    }

    /// Async twin of [`stream_on`](Self::stream_on).
    pub async fn stream_on_async(&mut self) -> Result<()> {
        self.write_reg_async(MODE_SELECT, STREAMING).await
    }

    /// Async twin of [`stream_off`](Self::stream_off).
    pub async fn stream_off_async(&mut self) -> Result<()> {
        self.write_reg_async(MODE_SELECT, STANDBY).await
    }

    /// Async twin of [`set_exposure_raw`](Self::set_exposure_raw).
    pub async fn set_exposure_raw_async(&mut self, raw: u32) -> Result<u32> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let clamped = raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        self.write_multi_async(EXPOSURE, clamped, 3).await?;
        self.exposure = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_exposure_us`](Self::set_exposure_us).
    pub async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.exposure_us_to_raw(exposure_us, self.continuous_clock);
        self.set_exposure_raw_async(raw).await
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.budget_capped_exposure_raw(
            self.frame_length,
            self.continuous_clock,
            desired_us,
            vblank_guard_us,
        );
        self.set_exposure_raw_async(raw).await
    }

    /// Async twin of [`set_gain_code`](Self::set_gain_code).
    pub async fn set_gain_code_async(&mut self, code: u8) -> Result<u8> {
        let clamped = code.clamp(ANALOGUE_GAIN_RANGE.min as u8, ANALOGUE_GAIN_RANGE.max as u8);
        self.write_reg_async(ANALOGUE_GAIN, clamped).await?;
        self.analogue_gain = clamped;
        Ok(clamped)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u8> {
        self.set_gain_code_async(gain_q8_to_code(gain_q8)).await
    }

    /// Async twin of [`set_frame_length`](Self::set_frame_length).
    pub async fn set_frame_length_async(&mut self, lines: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let applied = lines.clamp(entry.frame_length_min(), entry.frame_length_max());
        let max_exp = exposure_max(applied);
        if self.exposure > max_exp {
            self.write_multi_async(EXPOSURE, max_exp, 3).await?;
            self.exposure = max_exp;
        }
        self.write_multi_async(FRAME_LENGTH, applied, 2).await?;
        self.frame_length = applied;
        Ok(applied)
    }

    /// Async twin of [`set_frame_rate_hz_x10`](Self::set_frame_rate_hz_x10).
    pub async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let lines = entry
            .frame_length_for_fps_x10(fps_x10, self.continuous_clock)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_frame_length_async(lines).await?;
        Ok(entry.frame_rate_hz_x10(applied, self.continuous_clock))
    }

    /// Async twin of [`set_exposure_gain_atomic`](Self::set_exposure_gain_atomic).
    pub async fn set_exposure_gain_atomic_async(
        &mut self,
        exposure_raw: u32,
        gain_code: u8,
    ) -> Result<(u32, u8)> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let exp = exposure_raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        let gain = gain_code.clamp(ANALOGUE_GAIN_RANGE.min as u8, ANALOGUE_GAIN_RANGE.max as u8);
        self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_START).await?;
        let res = async {
            self.write_multi_async(EXPOSURE, exp, 3).await?;
            self.write_reg_async(ANALOGUE_GAIN, gain).await?;
            self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_END).await
        }
        .await;
        if let Err(err) = res {
            let _ = self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_END).await;
            return Err(err);
        }
        self.write_reg_async(GROUP_ACCESS, GROUP_LAUNCH).await?;
        self.exposure = exp;
        self.analogue_gain = gain;
        Ok((exp, gain))
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        self.flip_horizontal = horizontal;
        self.flip_vertical = vertical;
        let (f1, f2) = self.format_regs(entry);
        self.write_reg_async(FORMAT1, f1).await?;
        self.write_reg_async(FORMAT2, f2).await
    }

    /// Async twin of [`set_hflip`](Self::set_hflip).
    pub async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(flip, self.flip_vertical).await
    }

    /// Async twin of [`set_vflip`](Self::set_vflip).
    pub async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        self.set_flips_async(self.flip_horizontal, flip).await
    }

    /// Async twin of [`set_test_pattern`](Self::set_test_pattern).
    pub async fn set_test_pattern_async(&mut self, pattern: u8) -> Result<()> {
        let reg_val = Self::pattern_reg(pattern)?;
        self.write_reg_async(TEST_PATTERN, reg_val).await?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u16, value: u8) -> Result<()> {
        write_async(&mut self.bus, self.address, register, value).await
    }

    async fn write_multi_async(&mut self, register: u16, value: u32, count: u16) -> Result<()> {
        for offset in 0..count {
            let shift = 8 * u32::from(count - 1 - offset);
            self.write_reg_async(register + offset, (value >> shift) as u8)
                .await?;
        }
        Ok(())
    }
}

impl<B: I2c> CameraControl for Ov9782I2c<B> {
    fn stream_on(&mut self) -> Result<()> {
        Ov9782I2c::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov9782I2c::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9782I2c::set_exposure_us(self, exposure_us)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9782I2c::set_gain_q8(self, gain_q8).map(u16::from)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9782I2c::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov9782I2c::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov9782I2c::set_vflip(self, flip)
    }
}

impl<B: I2c> BudgetCappedExposure for Ov9782I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov9782I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov9782I2c::max_exposure_us(self, vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9782I2c::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us)
    }
}

impl<B: I2c> FrameRateVtsControl for Ov9782I2c<B> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        match self.mode() {
            Some(entry) => (
                entry.frame_length_min().min(u16::MAX as u32) as u16,
                entry.frame_length_max().min(u16::MAX as u32) as u16,
            ),
            None => (0, 0),
        }
    }

    fn current_vts(&self) -> u16 {
        if self.mode().is_some() {
            self.frame_length.min(u16::MAX as u32) as u16
        } else {
            0
        }
    }

    fn frame_period_us(&self) -> u32 {
        Ov9782I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us, self.continuous_clock),
            None => 0,
        }
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov9782I2c::set_frame_length(self, u32::from(vts))
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov9782I2c<B> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov9782I2c::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov9782I2c::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9782I2c::set_exposure_us_async(self, exposure_us).await
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9782I2c::set_gain_q8_async(self, gain_q8)
            .await
            .map(u16::from)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9782I2c::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9782I2c::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9782I2c::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov9782I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov9782I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov9782I2c::max_exposure_us(self, vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9782I2c::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov9782I2c<B> {
    type Error = Status;

    fn vts_limits(&self) -> (u16, u16) {
        match self.mode() {
            Some(entry) => (
                entry.frame_length_min().min(u16::MAX as u32) as u16,
                entry.frame_length_max().min(u16::MAX as u32) as u16,
            ),
            None => (0, 0),
        }
    }

    fn current_vts(&self) -> u16 {
        if self.mode().is_some() {
            self.frame_length.min(u16::MAX as u32) as u16
        } else {
            0
        }
    }

    fn frame_period_us(&self) -> u32 {
        Ov9782I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us, self.continuous_clock),
            None => 0,
        }
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov9782I2c::set_frame_length_async(self, u32::from(vts))
            .await
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}
