//! The OV9282 monochrome global-shutter sensor: its registers, mode table, and single register
//! write path.
//!
//! Status: **untested on hardware** (untested on board).
//!
//! Provenance: register addresses, mode tables, clock ratios, and control limits are interface
//! facts transcribed from two sources, with this crate's own Rust implementation:
//!
//! 1. Mainline Linux v7.3.5 `drivers/media/i2c/ov9282.c`: `common_regs` (lines 236-298),
//!    `mode_1280x800_regs` (lines 307-336), `mode_1280x720_regs` (lines 338-367),
//!    `mode_640x400_regs` (lines 369-397), `bitdepth_regs` (lines 886-894),
//!    `supported_modes` (lines 400-462), `OV9282_ID = 0x9281` (line 41),
//!    `OV9282_EXPOSURE_OFFSET = 25` (line 69), `OV9282_AGAIN_MIN..=MAX = 0x10..=0xff`
//!    (lines 84-85), `OV9282_FLIP_BIT = 0x04` (line 98), and `OV9282_GATED_CLOCK = 0x20`
//!    (line 101).
//! 2. OmniVision OV9282 register map: group hold (`0x3208` with `0x00`/`0x10`/`0xa0`),
//!    OTP program guard (`0x3d80`), frame-off count (`0x4242`), test patterns (`0x5e00`), the
//!    strobe output (`0x3006` bit 3, `0x3920`, `0x3925..=0x3928`) and the `FSIN` external
//!    trigger (`0x3006`, `0x302c`, `0x302f`, `0x3030`, `0x303f`, `0x3823`, `0x4f00`).
//!
//! The OV9281 has the same register map and answers the same chip ID (`0x9281`): this crate is
//! the driver for both.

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

/// Default 7-bit SCCB/I2C address of the OV9282.
pub const DEFAULT_ADDRESS: u8 = 0x60;

/// OTP programming trigger (OmniVision OV9282 register map). Irreversible; never written by this
/// driver.
pub const OTP_PROGRAM: u16 = 0x3d80;

/// Chip ID register: two bytes, big-endian (Linux v7.3.5 `ov9282.c:40`, `OV9282_REG_ID`).
pub const CHIP_ID: u16 = 0x300a;
/// Expected OV9282/OV9281 chip ID (Linux v7.3.5 `ov9282.c:41`, `OV9282_ID = 0x9281`).
pub const CHIP_ID_EXPECTED: u16 = 0x9281;

/// Streaming mode register (Linux v7.3.5 `ov9282.c:25-27`).
pub const MODE_SELECT: u16 = 0x0100;
pub const STANDBY: u8 = 0x00;
pub const STREAMING: u8 = 0x01;

/// Software reset register (Linux v7.3.5 `ov9282.c:232` note; OmniVision OV9282 register map).
/// Writing [`SOFT_RESET_CMD`] resets all registers to defaults and leaves the sensor in standby.
/// Wait [`crate::SOFT_RESET_NS`] (5 ms) before the next register write.
pub const SOFT_RESET: u16 = 0x0103;
pub const SOFT_RESET_CMD: u8 = 0x01;

/// PLL2 multiplier register (Linux v7.3.5 `ov9282.c:29-31`, `OV9282_REG_PLL_CTRL_0D`).
pub const PLL2_MULTIPLIER: u16 = 0x030d;
/// Analog core bit-depth register (Linux v7.3.5 `ov9282.c:92-94`, `OV9282_REG_ANA_CORE_2`).
pub const ANA_CORE_2: u16 = 0x3662;

/// Exposure register: 20 bits across `0x3500..=0x3502` in sixteenths of a line
/// (Linux v7.3.5 `ov9282.c:67,542`, `OV9282_REG_EXPOSURE`).
pub const EXPOSURE: u16 = 0x3500;
/// Analogue gain register (Linux v7.3.5 `ov9282.c:83`, `OV9282_REG_AGAIN`).
pub const ANALOGUE_GAIN: u16 = 0x3509;

/// Group access register (OmniVision OV9282 register map). Writes between `GROUP_HOLD_START` and
/// `GROUP_HOLD_END` are captured and latch together on `GROUP_LAUNCH`.
pub const GROUP_ACCESS: u16 = 0x3208;
/// Group 0: start capturing.
pub const GROUP_HOLD_START: u8 = 0x00;
/// Group 0: stop capturing.
pub const GROUP_HOLD_END: u8 = 0x10;
/// Group 0: launch at next vertical blanking.
pub const GROUP_LAUNCH: u8 = 0xa0;

/// Horizontal timing register (HTS), two pixel clocks per step
/// (Linux v7.3.5 `ov9282.c:33,641-642`, `OV9282_REG_TIMING_HTS`).
pub const LINE_LENGTH: u16 = 0x380c;
/// Vertical timing register (VTS / LPFR), in lines
/// (Linux v7.3.5 `ov9282.c:37`, `OV9282_REG_LPFR`).
pub const FRAME_LENGTH: u16 = 0x380e;

/// Timing format registers controlling vertical flip and horizontal mirror
/// (Linux v7.3.5 `ov9282.c:96-98`, `OV9282_REG_TIMING_FORMAT_1` / `_2`).
pub const FORMAT1: u16 = 0x3820;
pub const FORMAT2: u16 = 0x3821;
/// Flip (in `FORMAT1`) and mirror (in `FORMAT2`) bit (Linux v7.3.5 `ov9282.c:98`, `OV9282_FLIP_BIT`).
pub const FLIP_BIT: u8 = 0x04;

/// Number of frames masked by the frame-control block after streaming starts
/// (OmniVision OV9282 register map).
pub const FRAME_OFF_COUNT: u16 = 0x4242;
/// Frames masked at the sensor on each start.
pub const FIRST_FRAMES_MASKED: u8 = 1;

/// MIPI control register 00 (Linux v7.3.5 `ov9282.c:100-101`, `OV9282_REG_MIPI_CTRL00`).
pub const MIPI_CTRL00: u16 = 0x4800;
/// Gate the CSI-2 clock lane between lines (Linux v7.3.5 `ov9282.c:101`, `OV9282_GATED_CLOCK`).
pub const GATED_CLOCK: u8 = 0x20;

/// System control 06: the `VSYNC` and `STROBE` pad output enables.
pub const SC_CTRL_06: u16 = 0x3006;
/// [`SC_CTRL_06`] free-running: `VSYNC` out (what [`COMMON`] writes).
pub const SC_CTRL_06_FREE_RUN: u8 = 0x04;
/// [`SC_CTRL_06`] bit 3: the `STROBE` pad drives.
pub const SC_CTRL_06_STROBE_EN: u8 = 0x08;
/// Low-power sleep period, high byte, used in `FSIN` trigger mode.
pub const LP_SLEEP_HI: u16 = 0x302c;
/// Low-power sleep period, low byte.
pub const LP_SLEEP_LO: u16 = 0x302f;
/// Low-power control.
pub const LP_CTRL: u16 = 0x3030;
/// [`LP_CTRL`] free-running (what [`COMMON`] writes).
pub const LP_CTRL_FREE_RUN: u8 = 0x10;
/// [`LP_CTRL`] bit 2: an `FSIN` edge wakes the sensor for a frame.
pub const LP_CTRL_FSIN_WAKEUP: u8 = 0x04;
/// Frames taken for each `FSIN` edge.
pub const FRAME_ON_NUM: u16 = 0x303f;
/// External VSYNC timing.
pub const TIMING_EXT_VSYNC: u16 = 0x3823;
/// [`TIMING_EXT_VSYNC`]: lock the frame timing to the external edge.
pub const TIMING_EXT_VSYNC_EN: u8 = 0x30;
/// Strobe pulse control ([`COMMON`] writes `0xff`).
pub const PWM_CTRL_20: u16 = 0x3920;
/// The strobe's frame span, four bytes, most significant first (`0x3925..=0x3928`).
pub const STROBE_FRAME_SPAN: u16 = 0x3925;
/// The strobe frame span after reset.
pub const DEFAULT_STROBE_FRAME_SPAN: u32 = 0x0000_001a;
/// Power-save control: `0x01` holds the sensor asleep between `FSIN` edges.
pub const PSV_CTRL: u16 = 0x4f00;

/// The `STROBE` output: whether the pad drives, and its frame span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StrobeConfig {
    /// The pad drives ([`SC_CTRL_06`] bit 3, [`PWM_CTRL_20`] = `0xff`).
    pub enabled: bool,
    /// The pulse's frame span ([`STROBE_FRAME_SPAN`]).
    pub frame_span: u32,
}

impl StrobeConfig {
    /// The pad does not drive; the span is the reset value.
    #[must_use]
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            frame_span: DEFAULT_STROBE_FRAME_SPAN,
        }
    }

    /// The pad drives a pulse of `frame_span`.
    #[must_use]
    pub const fn enabled(frame_span: u32) -> Self {
        Self {
            enabled: true,
            frame_span,
        }
    }
}

impl Default for StrobeConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

/// What starts a frame: the sensor's own timing, or an edge on the `FSIN` pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TriggerMode {
    /// The sensor's own frame timing.
    #[default]
    FreeRunning,
    /// An edge on `FSIN` takes `frames_per_trigger` frames (`1..=255`).
    ExternalFsin {
        /// Frames taken for each edge ([`FRAME_ON_NUM`]).
        frames_per_trigger: u8,
        /// Lock the frame timing to the edge ([`TIMING_EXT_VSYNC`]).
        ext_vsync_sync: bool,
    },
}

/// Test pattern control register (OmniVision OV9282 register map; cleared in Linux v7.3.5
/// `ov9282.c:292`).
pub const TEST_PATTERN: u16 = 0x5e00;
/// `TEST_PATTERN` register values; contract code `n` maps to `TEST_PATTERNS[n - 1]`.
/// Bit 7 enables the generator, bits 3..2 select bar style, and bits 1..0 select pattern type
/// (OmniVision OV9282 register map).
pub const TEST_PATTERNS: [u8; 7] = [
    0x80, // Bars.
    0x84, // Bars darkening top to bottom.
    0x88, // Bars darkening right to left.
    0x8c, // Bars darkening bottom to top.
    0x81, // Random data.
    0x82, // Squares.
    0x83, // Black.
];

/// Lines of the frame an exposure may not reach (Linux v7.3.5 `ov9282.c:69`,
/// `OV9282_EXPOSURE_OFFSET = 25`).
pub const EXPOSURE_MARGIN: u32 = 25;
/// Fractional bits in the exposure register (`0x3500..=0x3502` holds `lines << 4`,
/// Linux v7.3.5 `ov9282.c:542`).
pub const EXPOSURE_FRACTION_BITS: u8 = 4;
/// Shortest exposure: 1 line (`16` in sixteenths of a line; Linux v7.3.5 `ov9282.c:68`,
/// `OV9282_EXPOSURE_MIN = 1`).
pub const EXPOSURE_MIN: u32 = 1 << EXPOSURE_FRACTION_BITS;
/// Linear Q4.4 analogue gain range (`0x10` = 1.0x up to `0xff` ~= 15.94x;
/// Linux v7.3.5 `ov9282.c:84-87`, `OV9282_AGAIN_MIN..=OV9282_AGAIN_MAX`).
pub const ANALOGUE_GAIN_RANGE: GainRange = GainRange {
    min: 0x10,
    max: 0xff,
    unity: 0x10,
    step: 1,
    law: GainLaw::Linear,
};

/// The OV9282 has no embedded data lines enabled in these modes.
pub const EMBEDDED_DATA: EmbeddedData = EmbeddedData::None;
/// Default exposure in lines after `select_mode` (Linux v7.3.5 `ov9282.c:71`,
/// `OV9282_EXPOSURE_DEFAULT = 0x0282` = 642).
pub const DEFAULT_EXPOSURE_LINES: u32 = 642;
/// Maximum vertical blanking in lines (Linux v7.3.5 `ov9282.c:407,426,449`, `vblank_max = 51540`).
const VBLANK_MAX: u32 = 51_540;
/// Default vertical blanking in lines after `select_mode`
/// (Linux v7.3.5 `ov9282.c:405,424,447`, `vblank = 1022`).
pub const DEFAULT_VBLANK: u32 = 1022;

/// Native pixel array size: 1280x800 active pixels plus 8 dummy rows/columns on each edge
/// (Linux v7.3.5 `ov9282.c:124-129`).
pub const ARRAY_WIDTH: u32 = 1296;
pub const ARRAY_HEIGHT: u32 = 816;

/// CSI-2 lane count and link rate (Linux v7.3.5 `ov9282.c:111-112`: 2 lanes, 400 MHz DDR = 800 Mbps/lane).
const LANES: u8 = 2;
const LINK_RATE_MBPS: u32 = 800;
/// HTS register values derived from Linux v7.3.5 `ov9282.c:404,423,446,641-642`:
/// `(width + hblank_min) >> 1` gives `728` for continuous clock and `765` for gated clock
/// across all three windows.
const LINE_LENGTH_CONTINUOUS: u32 = 728;
const LINE_LENGTH_GATED: u32 = 765;

/// Monochrome global-shutter array: no Bayer colour filter array, regardless of flips.
pub const BAYER: BayerOrder = BayerOrder::Mono;

/// Bit-depth-dependent PLL, analog core, and CSI-2 settings
/// (Linux v7.3.5 `ov9282.c:29-31,92-94,115-118,886-894`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Depth {
    pub bit_depth: u8,
    /// CSI-2 data type code (`0x2b` for RAW10, `0x2a` for RAW8).
    data_type: u8,
    /// PLL2 multiplier (`0x030d`): system clock is `24 MHz / 3 * multiplier / 8`.
    pub pll2_multiplier: u8,
    /// Analog core 2 (`0x3662`).
    pub ana_core_2: u8,
    sys_clk_hz: u64,
    /// Link pixel rate: `link_rate_mbps * lanes / bit_depth`.
    pixel_rate_hz: u64,
    black_level: u16,
}

/// 10-bit monochrome (Y10 / RAW10): 80 MHz system clock, 160 Mpix/s link pixel rate
/// (Linux v7.3.5 `ov9282.c:31,94,115-116,888-889`).
const RAW10: Depth = Depth {
    bit_depth: 10,
    data_type: 0x2b,
    pll2_multiplier: 0x50,
    ana_core_2: 0x05,
    sys_clk_hz: 80_000_000,
    pixel_rate_hz: 160_000_000,
    black_level: 64,
};

/// 8-bit monochrome (Y8 / RAW8): 96 MHz system clock, 200 Mpix/s link pixel rate
/// (Linux v7.3.5 `ov9282.c:30,93,117-118,891-892`).
const RAW8: Depth = Depth {
    bit_depth: 8,
    data_type: 0x2a,
    pll2_multiplier: 0x60,
    ana_core_2: 0x07,
    sys_clk_hz: 96_000_000,
    pixel_rate_hz: 200_000_000,
    black_level: 16,
};

/// Readout window and mode-specific registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub width: u16,
    pub height: u16,
    /// Array pixels per output pixel across and down (`1`, or `2` for monochrome 2x2 binning).
    pub binning: u8,
    /// Array start and end column and row (inclusive), including dummy rows and columns.
    pub array: [u16; 4],
    /// Window offset into the array readout, in output pixels.
    pub offset: (u16, u16),
    pub x_inc: u8,
    pub y_inc: u8,
    /// `FORMAT1` (`0x3820`) with `FLIP_BIT` cleared.
    pub format1: u8,
    /// `FORMAT2` (`0x3821`) with `FLIP_BIT` cleared.
    pub format2: u8,
    /// Analog control register `0x3778`.
    pub analog: u8,
    pub blc: Blc,
    /// Minimum vertical blanking in lines.
    pub vblank_min: u32,
}

/// Black-level calibration and readout registers (`0x4003`, `0x4008..=0x4009`, `0x400c..=0x400d`,
/// `0x4507`, `0x4509`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blc {
    pub target: u8,
    pub up: (u8, u8),
    pub down: (u8, u8),
    pub read_4507: u8,
    pub read_4509: u8,
}

/// Common register sequence written for every mode.
///
/// Provenance: exact transcription of Linux v7.3.5 `drivers/media/i2c/ov9282.c:236-298`
/// (`common_regs`), omitting `(0x5e00, 0x00)` because `program()` and `configure_mode()` write
/// [`TEST_PATTERN`] (`0x5e00`) explicitly with the active test-pattern selection.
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

/// 1280x800 full active array readout.
///
/// Provenance: Linux v7.3.5 `drivers/media/i2c/ov9282.c:307-336` (`mode_1280x800_regs`) and
/// `supported_modes[MODE_1280_800]` (lines 401-419).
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
    analog: 0x00,
    blc: Blc {
        target: 0x40,
        up: (0x04, 0x0b),
        down: (0x00, 0x07),
        read_4507: 0x00,
        read_4509: 0x00,
    },
    vblank_min: 110,
};

/// 1280x720 top-cropped readout (top 720 active rows, not centred).
///
/// Provenance: Linux v7.3.5 `drivers/media/i2c/ov9282.c:338-367` (`mode_1280x720_regs`) and
/// `supported_modes[MODE_1280_720]` (lines 420-442). `format1` (`0x38`) and `format2` (`0x80`)
/// clear `FLIP_BIT` (bit 2) from Linux's `0x3c` and `0x84` so `set_flips` controls flip and mirror.
const WINDOW_720: Window = Window {
    width: 1280,
    height: 720,
    binning: 1,
    array: [0x000, 0x000, 0x50f, 0x2df],
    offset: (8, 8),
    x_inc: 0x11,
    y_inc: 0x11,
    format1: 0x38,
    format2: 0x80,
    analog: 0x00,
    blc: Blc {
        target: 0x40,
        up: (0x02, 0x05),
        down: (0x00, 0x03),
        read_4507: 0x00,
        read_4509: 0x80,
    },
    vblank_min: 41,
};

/// 640x400 true monochrome 2x2 binned readout of the whole active array.
///
/// Provenance: Linux v7.3.5 `drivers/media/i2c/ov9282.c:369-397` (`mode_640x400_regs`) and
/// `supported_modes[MODE_640_400]` (lines 443-461). Because the OV9282 is monochrome (no Bayer
/// CFA), it uses hardware 2x2 binning (`x_inc = 0x31`, `y_inc = 0x22`, `format1 = 0x60`,
/// `format2 = 0x01`, `analog = 0x10`, `read_4507 = 0x03`, `read_4509 = 0x80`).
const WINDOW_400: Window = Window {
    width: 640,
    height: 400,
    binning: 2,
    array: [0x000, 0x000, 0x50f, 0x32f],
    offset: (4, 4),
    x_inc: 0x31,
    y_inc: 0x22,
    format1: 0x60,
    format2: 0x01,
    analog: 0x10,
    blc: Blc {
        target: 0x40,
        up: (0x02, 0x05),
        down: (0x00, 0x03),
        read_4507: 0x03,
        read_4509: 0x80,
    },
    vblank_min: 22,
};

/// One sensor mode: a window combined with a bit depth. Mode `n` is `MODES[n]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeEntry {
    pub window: Window,
    pub depth: Depth,
    /// Whether this mode runs free (emitting frames every period without an external trigger).
    pub free_running: bool,
}

/// All supported modes, indexed by `select_mode`.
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

/// Global line length `G` in system clocks: reset value `0x05b0` (1456) of registers `0x382c/d`
/// (`hts_global_tx`, OmniVision OV9282/OV9782 family). Frame period is `(VTS - 1) * HTS + G`
/// system clocks. Untested on OV9282 hardware.
pub const GLOBAL_LINE_DEFAULT: u64 = 1456;

/// Line length register (`HTS`) for the selected CSI-2 clock mode.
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

    /// Default frame length in lines after `select_mode`.
    pub const fn frame_length_default(&self) -> u32 {
        self.window.height as u32 + DEFAULT_VBLANK
    }

    /// Region of the native array read by this mode.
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

    /// Full mode description in contract units with [`GLOBAL_LINE_DEFAULT`].
    pub fn describe(&self, continuous_clock: bool) -> Mode {
        self.describe_with_global_line(continuous_clock, GLOBAL_LINE_DEFAULT)
    }

    /// Full mode description for a given `global_line` in system clocks.
    pub fn describe_with_global_line(&self, continuous_clock: bool, global_line: u64) -> Mode {
        let line_length_reg = u64::from(line_length(continuous_clock));
        let line_time_ps = (line_length_reg * 1_000_000_000_000 / self.depth.sys_clk_hz) as u32;
        let readout_ps = line_length_reg * u64::from(self.window.height) * 1_000_000_000_000
            / self.depth.sys_clk_hz;
        let frame_length_min = self.frame_length_min();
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

    /// Pure-integer frame rate in tenths of a hertz (`Hz * 10`) at `frame_length` lines
    /// (returns `0` if `frame_length == 0`).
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

    /// Pure-integer conversion from microseconds to raw exposure units (sixteenths of a line,
    /// clamped to `EXPOSURE_MIN..=0x000F_FFFF`).
    pub const fn exposure_us_to_raw(&self, exposure_us: u32, continuous_clock: bool) -> u32 {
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

    /// Pure-integer conversion from raw exposure units (sixteenths of a line) to microseconds.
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

    /// Pure-integer frame period in microseconds for `frame_length` lines (`0` if `0`).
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

    /// Pure-integer `VTS` (lines) for `target_period_us`, rounded to the nearest line and clamped
    /// to `[frame_length_min(), min(frame_length_max(), u16::MAX)]`.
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

    /// Raw exposure (sixteenths of a line) for `desired_us`, capped inside the active frame
    /// period minus `vblank_guard_us` and `frame_length - EXPOSURE_MARGIN`.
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

    /// Maximum safe exposure in microseconds within `frame_length` minus `vblank_guard_us` and
    /// `EXPOSURE_MARGIN`.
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

/// Exact `n / d` for `d != 0` using 32-bit unsigned divisions so 32-bit MCUs avoid `__udivdi3`.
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

/// Converts Q8.8 fixed-point gain (`256` = `1.0x`) to OV9282 Q4.4 gain code (`0x10..=0xff`).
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

/// Sensor-wide capabilities.
pub fn sensor_info() -> SensorInfo {
    SensorInfo {
        modes: MODES.len() as u16,
        array_width: ARRAY_WIDTH,
        array_height: ARRAY_HEIGHT,
        test_patterns: TEST_PATTERNS.len() as u16,
        embedded_data: EMBEDDED_DATA,
    }
}

/// Largest raw exposure (sixteenths of a line) allowed by `frame_length`.
pub const fn exposure_max(frame_length: u32) -> u32 {
    (frame_length.saturating_sub(EXPOSURE_MARGIN)) << EXPOSURE_FRACTION_BITS
}

/// Single register write path: 16-bit big-endian address plus one data byte.
/// Refuses [`OTP_PROGRAM`] (`0x3d80`) with [`Status::NOT_PERMITTED`].
pub fn write<B: I2c>(bus: &mut B, address: u8, register: u16, value: u8) -> Result<()> {
    if register == OTP_PROGRAM {
        return Err(Status::NOT_PERMITTED);
    }
    let [high, low] = register.to_be_bytes();
    bus.write(address, &[high, low, value]).map_err(i2c_status)
}

/// Bind-time chip ID read: reads two bytes from [`CHIP_ID`] (`0x300a`) without writing any
/// register.
pub fn read_id<B: I2c>(bus: &mut B, address: u8) -> core::result::Result<u16, ErrorKind> {
    let mut value = [0; 2];
    bus.write_read(address, &CHIP_ID.to_be_bytes(), &mut value)
        .map_err(|err| ErrorKind::from_i2c(err.kind()))?;
    Ok(u16::from_be_bytes(value))
}

/// Reads two consecutive registers, most significant byte first.
pub fn read_u16<B: I2c>(bus: &mut B, address: u8, register: u16) -> Result<u16> {
    let mut value = [0; 2];
    bus.write_read(address, &register.to_be_bytes(), &mut value)
        .map_err(i2c_status)?;
    Ok(u16::from_be_bytes(value))
}

fn i2c_status<E: I2cError>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

/// Standalone `#![no_std]` OV9282 monochrome global-shutter camera driver owning an
/// `embedded-hal` I2C bus (blocking or async).
///
/// Shares the exact register tables, mode descriptors, and [`OTP_PROGRAM`] guard with the
/// `lemnosd` daemon driver in the crate root. Untested on hardware.
#[derive(Debug)]
pub struct Ov9282I2c<B> {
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
    strobe: StrobeConfig,
    trigger: TriggerMode,
}

impl<B> Ov9282I2c<B> {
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
            strobe: StrobeConfig::disabled(),
            trigger: TriggerMode::FreeRunning,
        })
    }

    /// The strobe output as last set; disabled after [`configure_mode`](Self::configure_mode).
    pub const fn strobe(&self) -> StrobeConfig {
        self.strobe
    }

    /// The trigger mode as last set; free-running after [`configure_mode`](Self::configure_mode).
    pub const fn trigger_mode(&self) -> TriggerMode {
        self.trigger
    }

    /// [`SC_CTRL_06`] for a trigger mode and a strobe setting.
    const fn sc_ctrl_06(trigger: TriggerMode, strobe: StrobeConfig) -> u8 {
        let base = match trigger {
            TriggerMode::FreeRunning => SC_CTRL_06_FREE_RUN,
            TriggerMode::ExternalFsin { .. } => 0x00,
        };
        if strobe.enabled {
            base | SC_CTRL_06_STROBE_EN
        } else {
            base
        }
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

    /// Maximum safe exposure in microseconds within the active frame period minus
    /// `vblank_guard_us` and `EXPOSURE_MARGIN`, if a mode is configured.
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

impl<B> SensorTimingInfo for Ov9282I2c<B> {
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

impl<B: I2c> Ov9282I2c<B> {
    /// Non-destructively verifies that the chip ID matches [`CHIP_ID_EXPECTED`] (`0x9281`).
    pub fn probe(&mut self) -> Result<u16> {
        let id = read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if id != CHIP_ID_EXPECTED {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Puts the sensor in standby and issues a software reset (`0x0103 = 0x01`).
    ///
    /// Wait [`crate::SOFT_RESET_NS`] (5 ms) before calling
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
        // COMMON wrote the free-running values of SC_CTRL_06 and LP_CTRL.
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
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

    /// Sets exposure in microseconds using pure integer math, returning the programmed raw value.
    pub fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.exposure_us_to_raw(exposure_us, self.continuous_clock);
        self.set_exposure_raw(raw)
    }

    /// Sets exposure in microseconds, capped inside the active frame period minus
    /// `vblank_guard_us` and `EXPOSURE_MARGIN`.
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

    /// Sets linear Q4.4 analogue gain code (`0x10..=0xff`, clamped).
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

    /// Atomically updates exposure and gain under Group 0 hold (`0x3208`: `0x00` -> writes ->
    /// `0x10` -> `0xa0`) so both latch on the same frame.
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

    /// Sets the `STROBE` output: its frame span, then the pad's enable.
    pub fn set_strobe(&mut self, config: StrobeConfig) -> Result<()> {
        self.write_multi(STROBE_FRAME_SPAN, config.frame_span, 4)?;
        self.write_reg(PWM_CTRL_20, if config.enabled { 0xff } else { 0x00 })?;
        self.write_reg(SC_CTRL_06, Self::sc_ctrl_06(self.trigger, config))?;
        self.strobe = config;
        Ok(())
    }

    /// Stops the `STROBE` pad driving.
    pub fn disable_strobe(&mut self) -> Result<()> {
        self.set_strobe(StrobeConfig::disabled())
    }

    /// Reads the strobe's frame span back from the sensor.
    pub fn read_strobe_frame_span(&mut self) -> Result<u32> {
        let high = read_u16(&mut self.bus, self.address, STROBE_FRAME_SPAN)?;
        let low = read_u16(&mut self.bus, self.address, STROBE_FRAME_SPAN + 2)?;
        Ok(u32::from(high) << 16 | u32::from(low))
    }

    /// Chooses what starts a frame. `ExternalFsin` with no frames per edge is refused with
    /// [`Status::INVALID_ARGUMENT`]. Entering it leaves the sensor in standby, armed for the
    /// first edge.
    pub fn set_trigger_mode(&mut self, mode: TriggerMode) -> Result<()> {
        match mode {
            TriggerMode::FreeRunning => {
                self.write_reg(PSV_CTRL, 0x00)?;
                self.write_reg(LP_CTRL, LP_CTRL_FREE_RUN)?;
                self.write_reg(TIMING_EXT_VSYNC, 0x00)?;
                self.write_reg(SC_CTRL_06, Self::sc_ctrl_06(mode, self.strobe))?;
            }
            TriggerMode::ExternalFsin {
                frames_per_trigger,
                ext_vsync_sync,
            } => {
                if frames_per_trigger == 0 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                self.write_reg(PSV_CTRL, 0x01)?;
                self.write_reg(LP_CTRL, LP_CTRL_FSIN_WAKEUP)?;
                self.write_reg(FRAME_ON_NUM, frames_per_trigger)?;
                self.write_reg(LP_SLEEP_HI, 0x00)?;
                self.write_reg(LP_SLEEP_LO, 0x7f)?;
                self.write_reg(
                    TIMING_EXT_VSYNC,
                    if ext_vsync_sync {
                        TIMING_EXT_VSYNC_EN
                    } else {
                        0x00
                    },
                )?;
                self.write_reg(SC_CTRL_06, Self::sc_ctrl_06(mode, self.strobe))?;
                self.write_reg(MODE_SELECT, STANDBY)?;
            }
        }
        self.trigger = mode;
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
impl<B: lemnos_hal::asynch::i2c::I2c> Ov9282I2c<B> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u16> {
        let id = read_u16_async(&mut self.bus, self.address, CHIP_ID).await?;
        if id != CHIP_ID_EXPECTED {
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
        // COMMON wrote the free-running values of SC_CTRL_06 and LP_CTRL.
        self.strobe = StrobeConfig::disabled();
        self.trigger = TriggerMode::FreeRunning;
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

    /// Async twin of [`set_strobe`](Self::set_strobe).
    pub async fn set_strobe_async(&mut self, config: StrobeConfig) -> Result<()> {
        self.write_multi_async(STROBE_FRAME_SPAN, config.frame_span, 4)
            .await?;
        self.write_reg_async(PWM_CTRL_20, if config.enabled { 0xff } else { 0x00 })
            .await?;
        self.write_reg_async(SC_CTRL_06, Self::sc_ctrl_06(self.trigger, config))
            .await?;
        self.strobe = config;
        Ok(())
    }

    /// Async twin of [`disable_strobe`](Self::disable_strobe).
    pub async fn disable_strobe_async(&mut self) -> Result<()> {
        self.set_strobe_async(StrobeConfig::disabled()).await
    }

    /// Async twin of [`read_strobe_frame_span`](Self::read_strobe_frame_span).
    pub async fn read_strobe_frame_span_async(&mut self) -> Result<u32> {
        let high = read_u16_async(&mut self.bus, self.address, STROBE_FRAME_SPAN).await?;
        let low = read_u16_async(&mut self.bus, self.address, STROBE_FRAME_SPAN + 2).await?;
        Ok(u32::from(high) << 16 | u32::from(low))
    }

    /// Async twin of [`set_trigger_mode`](Self::set_trigger_mode).
    pub async fn set_trigger_mode_async(&mut self, mode: TriggerMode) -> Result<()> {
        match mode {
            TriggerMode::FreeRunning => {
                self.write_reg_async(PSV_CTRL, 0x00).await?;
                self.write_reg_async(LP_CTRL, LP_CTRL_FREE_RUN).await?;
                self.write_reg_async(TIMING_EXT_VSYNC, 0x00).await?;
                self.write_reg_async(SC_CTRL_06, Self::sc_ctrl_06(mode, self.strobe))
                    .await?;
            }
            TriggerMode::ExternalFsin {
                frames_per_trigger,
                ext_vsync_sync,
            } => {
                if frames_per_trigger == 0 {
                    return Err(Status::INVALID_ARGUMENT);
                }
                self.write_reg_async(PSV_CTRL, 0x01).await?;
                self.write_reg_async(LP_CTRL, LP_CTRL_FSIN_WAKEUP).await?;
                self.write_reg_async(FRAME_ON_NUM, frames_per_trigger)
                    .await?;
                self.write_reg_async(LP_SLEEP_HI, 0x00).await?;
                self.write_reg_async(LP_SLEEP_LO, 0x7f).await?;
                self.write_reg_async(
                    TIMING_EXT_VSYNC,
                    if ext_vsync_sync {
                        TIMING_EXT_VSYNC_EN
                    } else {
                        0x00
                    },
                )
                .await?;
                self.write_reg_async(SC_CTRL_06, Self::sc_ctrl_06(mode, self.strobe))
                    .await?;
                self.write_reg_async(MODE_SELECT, STANDBY).await?;
            }
        }
        self.trigger = mode;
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

impl<B: I2c> CameraControl for Ov9282I2c<B> {
    fn stream_on(&mut self) -> Result<()> {
        Ov9282I2c::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov9282I2c::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9282I2c::set_exposure_us(self, exposure_us)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9282I2c::set_gain_q8(self, gain_q8).map(u16::from)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9282I2c::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov9282I2c::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov9282I2c::set_vflip(self, flip)
    }
}

impl<B: I2c> BudgetCappedExposure for Ov9282I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov9282I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov9282I2c::max_exposure_us(self, vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9282I2c::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us)
    }
}

impl<B: I2c> FrameRateVtsControl for Ov9282I2c<B> {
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
        Ov9282I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us, self.continuous_clock),
            None => 0,
        }
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov9282I2c::set_frame_length(self, u32::from(vts))
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov9282I2c<B> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov9282I2c::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov9282I2c::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov9282I2c::set_exposure_us_async(self, exposure_us).await
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov9282I2c::set_gain_q8_async(self, gain_q8)
            .await
            .map(u16::from)
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov9282I2c::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9282I2c::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov9282I2c::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov9282I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov9282I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov9282I2c::max_exposure_us(self, vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov9282I2c::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov9282I2c<B> {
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
        Ov9282I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us, self.continuous_clock),
            None => 0,
        }
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov9282I2c::set_frame_length_async(self, u32::from(vts))
            .await
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}
