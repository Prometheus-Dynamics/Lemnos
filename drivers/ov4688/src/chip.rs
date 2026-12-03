//! The OV4688 (shared silicon ID `0x4688` with OV4689) 4 MP rolling-shutter colour sensor:
//! its registers, mode table, piecewise-linear gain map, and single register write path.
//!
//! Status: **untested on hardware** (untested on board).
//!
//! Provenance: register addresses, init tables, timing values, and control limits are interface
//! facts transcribed from two sources, with this crate's own Rust implementation:
//!
//! 1. Mainline Linux v7.3.5 `drivers/media/i2c/ov4689.c`: `OV4689_REG_CHIP_ID` (`0x300a`,
//!    `CHIP_ID = 0x004688`, lines 27-28), `OV4689_REG_EXPOSURE` (`0x3500`, min 4, lines 30-32),
//!    `OV4689_REG_GAIN` (`0x3508`, default `0x80`, lines 34-36), `OV4689_REG_DIG_GAIN`
//!    (`0x352a`, `1..=0x7fff`, default `0x800`, lines 38-42), crop/timing registers
//!    (`0x3800..=0x3813`, `OV4689_HTS_DIVIDER = 4`, `OV4689_VTS_MAX = 0x7fff`, lines 44-59),
//!    flip registers (`0x3820`/`0x3821`, `OV4689_TIMING_FLIP_BOTH = 0x06`, inverted HFLIP
//!    polarity, lines 61-67, 678-687), BLC anchors (`0x4020..=0x4027`, lines 69-76, 442-446),
//!    `OV4689_REG_VFIFO_CTRL_01` (`0x4601 = 167`, lines 78, 432), test pattern (`0x5040`,
//!    lines 87-89, 276-282, 374-385), array geometry (`2720x1536`, dummy 16 cols / 8 rows,
//!    lines 91-97), `ov4689_2688x1520_regs` (lines 158-257), `supported_modes` (lines 259-272),
//!    `link_freq_menu_items` (`504 MHz`, line 274), `ov4689_gain_ranges` (lines 288-321, 607-630),
//!    and `ov4689_setup_timings` (lines 415-435).
//! 2. OmniVision OV4688/OV4689 register map: group hold (`0x3208` with `0x00`/`0x10`/`0xa0`),
//!    MIPI clock gating (`0x4800` bit 5), and OTP programming trigger (`0x3d80`).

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

/// Default 7-bit SCCB/I2C address of the OV4688/OV4689.
pub const DEFAULT_ADDRESS: u8 = 0x36;

/// OTP programming trigger (OmniVision OV4688/OV4689 register map). Irreversible; never written
/// by this driver.
pub const OTP_PROGRAM: u16 = 0x3d80;

/// Chip ID register: two bytes, big-endian (Linux v7.3.5 `ov4689.c:27`, `OV4689_REG_CHIP_ID`).
pub const CHIP_ID: u16 = 0x300a;
/// Expected OV4688/OV4689 silicon chip ID (Linux v7.3.5 `ov4689.c:28`, `CHIP_ID = 0x004688`).
pub const CHIP_ID_EXPECTED: u16 = 0x4688;

/// Streaming mode register (Linux v7.3.5 `ov4689.c:23-25`, `OV4689_REG_CTRL_MODE`).
pub const MODE_SELECT: u16 = 0x0100;
pub const STANDBY: u8 = 0x00;
pub const STREAMING: u8 = 0x01;

/// Software reset register (Linux v7.3.5 `ov4689.c:160`, `SC_CTRL0103`).
/// Writing [`SOFT_RESET_CMD`] resets all registers to defaults and leaves the sensor in standby.
/// Wait [`crate::SOFT_RESET_NS`] (5 ms) before the next register write.
pub const SOFT_RESET: u16 = 0x0103;
pub const SOFT_RESET_CMD: u8 = 0x01;

/// Exposure register: 20 bits across `0x3500..=0x3502` in sixteenths of a line
/// (Linux v7.3.5 `ov4689.c:30,660`, `OV4689_REG_EXPOSURE`).
pub const EXPOSURE: u16 = 0x3500;
/// Analogue gain register: 11-bit physical sensor gain across `0x3508..=0x3509`
/// (Linux v7.3.5 `ov4689.c:34,168,664`, `OV4689_REG_GAIN`).
pub const ANALOGUE_GAIN: u16 = 0x3508;
/// Digital gain register: 15-bit gain across `0x352a..=0x352b`
/// (Linux v7.3.5 `ov4689.c:38,689`, `OV4689_REG_DIG_GAIN`).
pub const DIGITAL_GAIN: u16 = 0x352a;

/// Group access register (OmniVision OV4688/OV4689 register map). Writes between
/// `GROUP_HOLD_START` and `GROUP_HOLD_END` are captured and latch together on `GROUP_LAUNCH`.
pub const GROUP_ACCESS: u16 = 0x3208;
/// Group 0: start capturing.
pub const GROUP_HOLD_START: u8 = 0x00;
/// Group 0: stop capturing.
pub const GROUP_HOLD_END: u8 = 0x10;
/// Group 0: launch at next vertical blanking.
pub const GROUP_LAUNCH: u8 = 0xa0;

/// Horizontal timing register (`HTS`), holding `hts_pixels / HTS_DIVIDER`
/// (Linux v7.3.5 `ov4689.c:51-52,674-676`, `OV4689_REG_HTS`).
pub const LINE_LENGTH: u16 = 0x380c;
/// Divider between pixel clocks (`hts_pixels`) and the `0x380c..=0x380d` register value
/// (Linux v7.3.5 `ov4689.c:52`, `OV4689_HTS_DIVIDER = 4`).
pub const HTS_DIVIDER: u32 = 4;

/// Vertical timing register (`VTS`), in lines (Linux v7.3.5 `ov4689.c:55-56`, `OV4689_REG_VTS`).
pub const FRAME_LENGTH: u16 = 0x380e;
/// Maximum `VTS` register value (Linux v7.3.5 `ov4689.c:56`, `OV4689_VTS_MAX = 0x7fff`).
pub const VTS_MAX: u32 = 0x7fff;

/// Timing format registers controlling vertical flip (`0x3820`) and horizontal flip (`0x3821`)
/// (Linux v7.3.5 `ov4689.c:61-67`, `OV4689_REG_TIMING_FORMAT1` / `_2`).
pub const FORMAT1: u16 = 0x3820;
pub const FORMAT2: u16 = 0x3821;
/// Array flip (`BIT(1)`) and digital flip (`BIT(2)`) toggled together to preserve Bayer order
/// (Linux v7.3.5 `ov4689.c:64-67`, `OV4689_TIMING_FLIP_BOTH = 0x06`).
pub const FLIP_BOTH: u8 = 0x06;

/// MIPI control register 00 (OmniVision OV4688/OV4689 register map).
pub const MIPI_CTRL00: u16 = 0x4800;
/// Gate the CSI-2 clock lane between lines (bit 5 of `0x4800`).
pub const GATED_CLOCK: u8 = 0x20;

/// Test pattern control register (Linux v7.3.5 `ov4689.c:87-89`, `OV4689_REG_TEST_PATTERN`).
pub const TEST_PATTERN: u16 = 0x5040;
/// `TEST_PATTERN` register values; contract code `n` (`1..=4`) maps to `TEST_PATTERNS[n - 1]`
/// (Linux v7.3.5 `ov4689.c:276-282,374-385`: `0x80 | (n - 1)`).
pub const TEST_PATTERNS: [u8; 4] = [
    0x80, // Vertical Color Bar Type 1.
    0x81, // Vertical Color Bar Type 2.
    0x82, // Vertical Color Bar Type 3.
    0x83, // Vertical Color Bar Type 4.
];

/// Whole lines of the frame an exposure may not reach (Linux v7.3.5 `ov4689.c:646,749`).
pub const EXPOSURE_MARGIN: u32 = 4;
/// Fractional bits in the exposure register (`0x3500..=0x3502` holds `lines << 4`,
/// Linux v7.3.5 `ov4689.c:660`).
pub const EXPOSURE_FRACTION_BITS: u8 = 4;
/// Shortest exposure in whole lines (Linux v7.3.5 `ov4689.c:31`, `OV4689_EXPOSURE_MIN = 4`).
pub const EXPOSURE_MIN_LINES: u32 = 4;
/// Shortest exposure in sixteenths of a line (`4 << 4 = 64`).
pub const EXPOSURE_MIN: u32 = EXPOSURE_MIN_LINES << EXPOSURE_FRACTION_BITS;
/// Default exposure in whole lines after `select_mode`
/// (Linux v7.3.5 `ov4689.c:264`, `.exp_def = 1536`).
pub const DEFAULT_EXPOSURE_LINES: u32 = 1536;

/// Linear logical analogue gain range (`128` = `1.0x` up to `2047` ~= `15.99x`), mapped to
/// physical register `0x3508..=0x3509` via [`map_analogue_gain`]
/// (Linux v7.3.5 `ov4689.c:36,288-321,755-759`).
pub const ANALOGUE_GAIN_RANGE: GainRange = GainRange {
    min: 128,
    max: 2047,
    unity: 128,
    step: 1,
    law: GainLaw::Linear,
};

/// Linear hardware digital gain range (`1..=0x7fff`, unity `0x800` = `1.0x`,
/// Linux v7.3.5 `ov4689.c:38-42`).
pub const DIGITAL_GAIN_RANGE: GainRange = GainRange {
    min: 1,
    max: 0x7fff,
    unity: 0x800,
    step: 1,
    law: GainLaw::Linear,
};

/// The OV4688 has no embedded data lines enabled in these modes.
pub const EMBEDDED_DATA: EmbeddedData = EmbeddedData::None;

/// Native pixel array size: 2688x1520 active pixels plus 16 dummy columns and 8 dummy rows on
/// each edge (Linux v7.3.5 `ov4689.c:94-97`).
pub const ARRAY_WIDTH: u32 = 2720;
pub const ARRAY_HEIGHT: u32 = 1536;
/// Active readout dimensions and crop origin.
pub const ACTIVE_WIDTH: u32 = 2688;
pub const ACTIVE_HEIGHT: u32 = 1520;
pub const DUMMY_COLUMNS: u32 = 16;
pub const DUMMY_ROWS: u32 = 8;

/// External input clock frequency (Linux v7.3.5 `ov4689.c:92`, `OV4689_XVCLK_FREQ`).
pub const XVCLK_HZ: u32 = 24_000_000;
/// Core pixel rate (Linux v7.3.5 `ov4689.c:268`, `.pixel_rate = 480000000`).
pub const PIXEL_RATE_HZ: u64 = 480_000_000;
/// `PIXEL_RATE_HZ / HTS_DIVIDER` in MHz (`120 MHz`), exact for integer timing math.
const PIXEL_RATE_DIV4_MHZ: u32 = 120;
/// CSI-2 lane count, per-lane data rate (`504 MHz` DDR = `1008 Mbps/lane`), RAW10 data type,
/// and 10-bit black level target (Linux v7.3.5 `ov4689.c:91,156,274,326`).
pub const LANES: u8 = 4;
pub const LINK_RATE_MBPS: u32 = 1008;
pub const BIT_DEPTH: u8 = 10;
pub const DATA_TYPE_RAW10: u8 = 0x2b;
pub const BLACK_LEVEL_RAW10: u16 = 64;

/// Bayer colour filter order (`MEDIA_BUS_FMT_SBGGR10_1X10`, Linux v7.3.5 `ov4689.c:326`).
/// Unchanged across flips because array and digital flip bits toggle together (`0x06`).
pub const BAYER: BayerOrder = BayerOrder::Bggr;

/// One segment of the OV4688/OV4689 logical-to-physical analogue gain mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GainSegment {
    logical_min: u32,
    logical_max: u32,
    offset: u32,
    divider: u32,
    physical_min: u32,
    physical_max: u32,
}

/// Four-segment piecewise-linear mapping from logical analogue gain (`0..=2047`, unity `128`)
/// to physical sensor gain register `0x3508..=0x3509` (with `0x3503 = 0x04`).
///
/// Provenance: exact transcription of Linux v7.3.5 `drivers/media/i2c/ov4689.c:288-321`
/// (`ov4689_gain_ranges`).
const GAIN_SEGMENTS: [GainSegment; 4] = [
    GainSegment {
        logical_min: 0,
        logical_max: 255,
        offset: 0,
        divider: 1,
        physical_min: 0,
        physical_max: 255,
    },
    GainSegment {
        logical_min: 256,
        logical_max: 511,
        offset: 252,
        divider: 2,
        physical_min: 376,
        physical_max: 504,
    },
    GainSegment {
        logical_min: 512,
        logical_max: 1023,
        offset: 758,
        divider: 4,
        physical_min: 884,
        physical_max: 1012,
    },
    GainSegment {
        logical_min: 1024,
        logical_max: 2047,
        offset: 1788,
        divider: 8,
        physical_min: 1912,
        physical_max: 2047,
    },
];

/// Maps linear logical analogue gain (`0..=2047`, `128` = `1.0x`) to the physical 11-bit
/// sensor gain code for register `0x3508..=0x3509` (when `0x3503 = 0x04`).
///
/// Values above `2047` are clamped to `2047` before mapping.
///
/// Provenance: exact algorithm of Linux v7.3.5 `drivers/media/i2c/ov4689.c:607-630`
/// (`ov4689_map_gain`).
pub const fn map_analogue_gain(logical: u32) -> u16 {
    let clamped_logical = if logical > 2047 { 2047 } else { logical };
    let mut i = 0usize;
    while i < GAIN_SEGMENTS.len() {
        let seg = GAIN_SEGMENTS[i];
        if clamped_logical >= seg.logical_min && clamped_logical <= seg.logical_max {
            let raw = seg.offset + clamped_logical / seg.divider;
            let physical = if raw < seg.physical_min {
                seg.physical_min
            } else if raw > seg.physical_max {
                seg.physical_max
            } else {
                raw
            };
            return physical as u16;
        }
        i += 1;
    }
    2043
}

/// Converts Q8.8 fixed-point gain (`256` = `1.0x`) to OV4688 logical analogue gain
/// (`128..=2047`, where `128` = `1.0x`).
pub const fn gain_q8_to_logical(gain_q8: u16) -> u16 {
    let logical = (gain_q8 as u32 + 1) >> 1;
    if logical < ANALOGUE_GAIN_RANGE.min {
        ANALOGUE_GAIN_RANGE.min as u16
    } else if logical > ANALOGUE_GAIN_RANGE.max {
        ANALOGUE_GAIN_RANGE.max as u16
    } else {
        logical as u16
    }
}

/// Common register sequence written for every mode.
///
/// Provenance: exact transcription of Linux v7.3.5 `drivers/media/i2c/ov4689.c:158-257`
/// (`ov4689_2688x1520_regs`), omitting `(0x0103, 0x01)` because `issue_reset()` / `soft_reset()`
/// writes software reset separately with a settle delay. Includes OTP power-up read/load
/// configuration (`0x3d85`, `0x3d8c`, `0x3d8d`), never the programming trigger (`0x3d80`).
pub const COMMON_REGS: &[(u16, u8)] = &[
    // System control
    (0x3000, 0x20),
    (0x3021, 0x03),
    // AEC PK: sensor-gain format
    (0x3503, 0x04),
    // ADC and analog control
    (0x3603, 0x40),
    (0x3604, 0x02),
    (0x3609, 0x12),
    (0x360c, 0x08),
    (0x360f, 0xe5),
    (0x3608, 0x8f),
    (0x3611, 0x00),
    (0x3613, 0xf7),
    (0x3616, 0x58),
    (0x3619, 0x99),
    (0x361b, 0x60),
    (0x361e, 0x79),
    (0x3634, 0x10),
    (0x3635, 0x10),
    (0x3636, 0x15),
    (0x3646, 0x86),
    (0x364a, 0x0b),
    // Sensor control
    (0x3700, 0x17),
    (0x3701, 0x22),
    (0x3703, 0x10),
    (0x370a, 0x37),
    (0x3706, 0x63),
    (0x3709, 0x3c),
    (0x370c, 0x30),
    (0x3710, 0x24),
    (0x3720, 0x28),
    (0x3729, 0x7b),
    (0x372b, 0xbd),
    (0x372c, 0xbc),
    (0x372e, 0x52),
    (0x373c, 0x0e),
    (0x373e, 0x33),
    (0x3743, 0x10),
    (0x3744, 0x88),
    (0x3745, 0xc0),
    (0x374c, 0x00),
    (0x374e, 0x23),
    (0x3751, 0x7b),
    (0x3753, 0xbd),
    (0x3754, 0xbc),
    (0x3756, 0x52),
    (0x376b, 0x20),
    (0x3774, 0x51),
    (0x3776, 0xbd),
    (0x3777, 0xbd),
    (0x3781, 0x18),
    (0x3783, 0x25),
    (0x3798, 0x1b),
    // Timing control
    (0x3819, 0x01),
    // OTP power-up read/load config (NOT 0x3d80 OTP program trigger)
    (0x3d85, 0x36),
    (0x3d8c, 0x71),
    (0x3d8d, 0xcb),
    // BLC registers
    (0x4001, 0x40),
    (0x401b, 0x00),
    (0x401d, 0x00),
    (0x401f, 0x00),
    // ADC sync control
    (0x4500, 0x6c),
    (0x4503, 0x01),
    // Temperature monitor
    (0x4d00, 0x04),
    (0x4d01, 0x42),
    (0x4d02, 0xd1),
    (0x4d03, 0x93),
    (0x4d04, 0xf5),
    (0x4d05, 0xc1),
    // Pre-ISP control
    (0x5050, 0x0c),
    // OTP-DPC control
    (0x5501, 0x10),
    (0x5503, 0x0f),
];

/// Crop, output size, window offset, and VFIFO registers for 2688x1520 readout.
///
/// Provenance: exact transcription of Linux v7.3.5 `drivers/media/i2c/ov4689.c:415-435`
/// (`ov4689_setup_timings`).
pub const TIMING_REGS: &[(u16, u8)] = &[
    // H_CROP_START = 8
    (0x3800, 0x00),
    (0x3801, 0x08),
    // V_CROP_START = 8
    (0x3802, 0x00),
    (0x3803, 0x08),
    // H_CROP_END = 2711 (0x0a97)
    (0x3804, 0x0a),
    (0x3805, 0x97),
    // V_CROP_END = 1531 (0x05fb)
    (0x3806, 0x05),
    (0x3807, 0xfb),
    // H_OUTPUT_SIZE = 2688 (0x0a80)
    (0x3808, 0x0a),
    (0x3809, 0x80),
    // V_OUTPUT_SIZE = 1520 (0x05f0)
    (0x380a, 0x05),
    (0x380b, 0xf0),
    // H_WIN_OFF = 8
    (0x3810, 0x00),
    (0x3811, 0x08),
    // V_WIN_OFF = 4
    (0x3812, 0x00),
    (0x3813, 0x04),
    // VFIFO_CTRL_01 = 167 (0xa7)
    (0x4601, 0xa7),
];

/// Black-level calibration anchor coordinates for 2688x1520 readout.
///
/// Provenance: exact transcription of Linux v7.3.5 `drivers/media/i2c/ov4689.c:437-448`
/// (`ov4689_setup_blc_anchors`).
pub const BLC_ANCHOR_REGS: &[(u16, u8)] = &[
    // ANCHOR_LEFT_START = 16 (0x0010)
    (0x4020, 0x00),
    (0x4021, 0x10),
    // ANCHOR_LEFT_END = 1999 (0x07cf)
    (0x4022, 0x07),
    (0x4023, 0xcf),
    // ANCHOR_RIGHT_START = 2400 (0x0960)
    (0x4024, 0x09),
    (0x4025, 0x60),
    // ANCHOR_RIGHT_END = 2415 (0x096f)
    (0x4026, 0x09),
    (0x4027, 0x6f),
];

/// One sensor mode: 2688x1520 RAW10 BGGR with a chosen horizontal line length (`HTS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModeEntry {
    pub width: u16,
    pub height: u16,
    /// Horizontal total size in pixel clocks (`0x380c..=0x380d` holds `hts_pixels / 4`).
    pub hts_pixels: u32,
    /// Minimum frame length (`VTS`) in lines.
    pub vts_min: u32,
    /// Default frame length (`VTS`) in lines after `select_mode`.
    pub vts_default: u32,
    /// Maximum frame length (`VTS`) in lines.
    pub vts_max: u32,
    /// Whether this mode runs free (emitting frames every period without an external trigger).
    pub free_running: bool,
}

/// All supported modes, indexed by `select_mode`:
///
/// - Mode 0: 2688x1520 RAW10 BGGR @ 30.00 fps (`hts_pixels = 10296`, reg `0x0a0e`, `vts = 1554`).
/// - Mode 1: 2688x1520 RAW10 BGGR @ 90.00 fps (`hts_pixels = 3432`, reg `0x035a`, `vts = 1554`).
///
/// Provenance: Linux v7.3.5 `drivers/media/i2c/ov4689.c:259-272` (`hts_def = 10296`,
/// `hts_min = 3432`, `vts_def = 1554`, `pixel_rate = 480_000_000`).
pub const MODES: [ModeEntry; 2] = [
    ModeEntry {
        width: ACTIVE_WIDTH as u16,
        height: ACTIVE_HEIGHT as u16,
        hts_pixels: 10_296,
        vts_min: 1554,
        vts_default: 1554,
        vts_max: VTS_MAX,
        free_running: true,
    },
    ModeEntry {
        width: ACTIVE_WIDTH as u16,
        height: ACTIVE_HEIGHT as u16,
        hts_pixels: 3_432,
        vts_min: 1554,
        vts_default: 1554,
        vts_max: VTS_MAX,
        free_running: true,
    },
];

impl ModeEntry {
    /// Register value written to [`LINE_LENGTH`] (`0x380c..=0x380d`): `hts_pixels / HTS_DIVIDER`.
    pub const fn hts_reg(&self) -> u32 {
        self.hts_pixels / HTS_DIVIDER
    }

    /// Shortest frame in lines.
    pub const fn frame_length_min(&self) -> u32 {
        self.vts_min
    }

    /// Longest frame in lines.
    pub const fn frame_length_max(&self) -> u32 {
        self.vts_max
    }

    /// Default frame length in lines after `select_mode`.
    pub const fn frame_length_default(&self) -> u32 {
        self.vts_default
    }

    /// Exact line duration in picoseconds: `hts_pixels * 1e12 / 480_000_000`.
    pub const fn line_time_ps(&self) -> u32 {
        ((self.hts_pixels as u64) * 1_000_000_000_000 / PIXEL_RATE_HZ) as u32
    }

    /// Active readout span in picoseconds: `height * line_time_ps`.
    pub const fn readout_ps(&self) -> u64 {
        (self.hts_pixels as u64) * (self.height as u64) * 1_000_000_000_000 / PIXEL_RATE_HZ
    }

    /// Region of the native array read by this mode.
    pub const fn crop(&self) -> Rect {
        Rect {
            x: DUMMY_COLUMNS,
            y: DUMMY_ROWS,
            width: self.width as u32,
            height: self.height as u32,
        }
    }

    /// Full mode description in contract units.
    pub fn describe(&self, continuous_clock: bool) -> Mode {
        let line_time_ps = self.line_time_ps();
        let readout_ps = self.readout_ps();
        let frame_offset_ps = 0;
        Mode {
            link: LinkConfig {
                lanes: LANES,
                virtual_channel: 0,
                data_type: DATA_TYPE_RAW10,
                bit_depth: BIT_DEPTH,
                continuous_clock,
                width: self.width.into(),
                height: self.height.into(),
                pixel_rate_hz: PIXEL_RATE_HZ,
                link_rate_mbps: LINK_RATE_MBPS,
            },
            bayer: BAYER,
            max_fps_milli: fps_milli_of(line_time_ps, frame_offset_ps, self.vts_min).unwrap_or(0),
            line_time_ps,
            line_length: self.hts_pixels,
            frame_length_min: self.vts_min,
            frame_length_max: self.vts_max,
            exposure_min: EXPOSURE_MIN,
            exposure_margin: EXPOSURE_MARGIN,
            exposure_fraction_bits: EXPOSURE_FRACTION_BITS,
            analogue_gain: ANALOGUE_GAIN_RANGE,
            digital_gain: DIGITAL_GAIN_RANGE,
            crop: self.crop(),
            binning_x: 1,
            binning_y: 1,
            black_level: BLACK_LEVEL_RAW10,
            drop_frames: 0,
            exposure_delay: 2,
            gain_delay: 2,
            frame_length_delay: 2,
            readout_ps,
            frame_offset_ps,
        }
    }

    /// Frame period in pixel clocks: `frame_length * hts_pixels`.
    pub const fn frame_period_clks(&self, frame_length: u32) -> u64 {
        (frame_length as u64) * (self.hts_pixels as u64)
    }

    /// Pure-integer frame rate in tenths of a hertz (`Hz * 10`) at `frame_length` lines
    /// (returns `0` if `frame_length == 0`).
    ///
    /// Divides both numerator (`PIXEL_RATE_HZ * 10`) and denominator (`frame_length * hts_pixels`)
    /// by `HTS_DIVIDER = 4` so the division uses 32-bit unsigned arithmetic with no `__udivdi3`.
    pub const fn frame_rate_hz_x10(&self, frame_length: u32) -> u32 {
        if frame_length == 0 {
            return 0;
        }
        let period_div4 = (frame_length as u64) * (self.hts_reg() as u64);
        let num = PIXEL_RATE_DIV4_MHZ * 10_000_000;
        if period_div4 > (num as u64) * 2 {
            return 0;
        }
        let p32 = period_div4 as u32;
        (num + p32 / 2) / p32
    }

    /// Maximum achievable frame rate in tenths of a hertz (`Hz * 10`) at `vts_min`.
    pub const fn max_fps_x10(&self) -> u32 {
        self.frame_rate_hz_x10(self.vts_min)
    }

    /// Pure-integer frame length (lines) needed to hit `fps_x10` (`Hz * 10`), rounded to the
    /// nearest line and clamped to `[vts_min, vts_max]`. Returns `None` if `fps_x10 == 0`.
    pub const fn frame_length_for_fps_x10(&self, fps_x10: u32) -> Option<u32> {
        if fps_x10 == 0 {
            return None;
        }
        let hts_reg = self.hts_reg();
        let num = PIXEL_RATE_DIV4_MHZ * 10_000_000;
        let target_div4 = if fps_x10 > num * 2 {
            0
        } else {
            (num + fps_x10 / 2) / fps_x10
        };
        let lines = (target_div4 + hts_reg / 2) / hts_reg;
        if lines < self.vts_min {
            Some(self.vts_min)
        } else if lines > self.vts_max {
            Some(self.vts_max)
        } else {
            Some(lines)
        }
    }

    /// Pure-integer conversion from microseconds to raw exposure units (sixteenths of a line,
    /// clamped to `EXPOSURE_MIN..=0x000F_FFFF`).
    pub const fn exposure_us_to_raw(&self, exposure_us: u32) -> u32 {
        // raw = exposure_us * 16 / (hts_pixels / 480) = exposure_us * 1920 / hts_reg.
        let hts_reg = self.hts_reg() as u16;
        let num = (exposure_us as u64) * (PIXEL_RATE_DIV4_MHZ as u64) * 16;
        let raw = div_u64_by_u16(num + (hts_reg as u64) / 2, hts_reg);
        if raw < EXPOSURE_MIN as u64 {
            EXPOSURE_MIN
        } else if raw > 0x000F_FFFF {
            0x000F_FFFF
        } else {
            raw as u32
        }
    }

    /// Pure-integer conversion from raw exposure units (sixteenths of a line) to microseconds.
    pub const fn raw_to_exposure_us(&self, raw: u32) -> u32 {
        // us = raw * hts_reg / 1920.
        let denom = (PIXEL_RATE_DIV4_MHZ * 16) as u16;
        let num = (raw as u64) * (self.hts_reg() as u64);
        let us = div_u64_by_u16(num + (denom as u64) / 2, denom);
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer frame period in microseconds for `frame_length` lines (`0` if `0`).
    pub const fn frame_period_us(&self, frame_length: u32) -> u32 {
        if frame_length == 0 {
            return 0;
        }
        // us = frame_length * hts_reg / 120.
        let denom = PIXEL_RATE_DIV4_MHZ as u16;
        let num = (frame_length as u64) * (self.hts_reg() as u64);
        let us = div_u64_by_u16(num.saturating_add((denom as u64) / 2), denom);
        if us > u32::MAX as u64 {
            u32::MAX
        } else {
            us as u32
        }
    }

    /// Pure-integer `VTS` (lines) for `target_period_us`, rounded to the nearest line and clamped
    /// to `[vts_min, min(vts_max, u16::MAX)]`.
    pub const fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        let hts_reg = self.hts_reg() as u16;
        let num = (target_period_us as u64) * (PIXEL_RATE_DIV4_MHZ as u64);
        let lines = div_u64_by_u16(num.saturating_add((hts_reg as u64) / 2), hts_reg);
        let min = self.vts_min as u64;
        let max_raw = self.vts_max as u64;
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
        let frame_us = self.frame_period_us(frame_length);
        let budget_us = frame_us.saturating_sub(vblank_guard_us);
        let capped_us = if desired_us < budget_us {
            desired_us
        } else {
            budget_us
        };
        let mut raw = self.exposure_us_to_raw(capped_us);
        if raw > hw_max {
            raw = hw_max;
        }
        while raw > EXPOSURE_MIN && self.raw_to_exposure_us(raw) > budget_us {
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
    pub const fn max_exposure_us(&self, frame_length: u32, vblank_guard_us: u32) -> u32 {
        let raw = self.budget_capped_exposure_raw(frame_length, u32::MAX, vblank_guard_us);
        self.raw_to_exposure_us(raw)
    }
}

const _: () = {
    let mut i = 0usize;
    while i < MODES.len() {
        let m = &MODES[i];
        assert!(m.hts_pixels.is_multiple_of(HTS_DIVIDER));
        let vts_min = m.frame_length_min();
        let vts_def = m.frame_length_default();
        assert!(m.frame_period_us(vts_min) > 10_000);
        assert!(m.max_exposure_us(vts_min, 500) <= m.frame_period_us(vts_min) - 500);
        assert!(m.budget_capped_exposure_raw(vts_min, u32::MAX, 0) <= exposure_max(vts_min));
        assert!(m.max_exposure_us(vts_def, 500) <= m.frame_period_us(vts_def) - 500);
        assert!(m.budget_capped_exposure_raw(vts_def, u32::MAX, 0) <= exposure_max(vts_def));
        i += 1;
    }
    assert!(MODES[0].line_time_ps() == 21_450_000);
    assert!(MODES[1].line_time_ps() == 7_150_000);
    assert!(MODES[0].max_fps_x10() == 300);
    assert!(MODES[1].max_fps_x10() == 900);
    assert!(map_analogue_gain(0) == 0);
    assert!(map_analogue_gain(128) == 128);
    assert!(map_analogue_gain(255) == 255);
    assert!(map_analogue_gain(256) == 380);
    assert!(map_analogue_gain(511) == 504);
    assert!(map_analogue_gain(512) == 886);
    assert!(map_analogue_gain(1023) == 1012);
    assert!(map_analogue_gain(1024) == 1916);
    assert!(map_analogue_gain(2047) == 2043);
};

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

/// Computes `FORMAT1` (`0x3820`, vertical) and `FORMAT2` (`0x3821`, horizontal) register values.
///
/// Horizontal flip polarity is inverted on OV4688/OV4689 (Linux v7.3.5 `ov4689.c:678-687`):
/// unflipped writes `FORMAT1 = 0x00`, `FORMAT2 = 0x06`.
pub const fn format_regs(flip_horizontal: bool, flip_vertical: bool) -> (u8, u8) {
    (
        if flip_vertical { FLIP_BOTH } else { 0x00 },
        if flip_horizontal { 0x00 } else { FLIP_BOTH },
    )
}

/// Single register write path: 16-bit big-endian address plus one data byte.
/// Refuses [`OTP_PROGRAM`] (`0x3d80`) with [`Status::INVALID_ARGUMENT`].
pub fn write<B: I2c>(bus: &mut B, address: u8, register: u16, value: u8) -> Result<()> {
    if register == OTP_PROGRAM {
        return Err(Status::INVALID_ARGUMENT);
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

/// Standalone `#![no_std]` OV4688/OV4689 colour rolling-shutter camera driver owning an
/// `embedded-hal` I2C bus (blocking or async).
///
/// Shares the exact register tables, mode descriptors, piecewise-linear analogue gain map, and
/// [`OTP_PROGRAM`] guard with the `lemnosd` daemon driver in the crate root.
/// Untested on hardware (untested on board).
#[derive(Debug)]
pub struct Ov4688I2c<B> {
    bus: B,
    address: u8,
    continuous_clock: bool,
    mode_index: Option<usize>,
    frame_length: u32,
    exposure: u32,
    analogue_gain: u16,
    digital_gain: u16,
    flip_horizontal: bool,
    flip_vertical: bool,
    test_pattern: u8,
}

impl<B> Ov4688I2c<B> {
    /// Creates a driver on `bus` at 7-bit `address` (`0x08..=0x77`, default [`DEFAULT_ADDRESS`]
    /// = `0x36`) without touching hardware yet.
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
            analogue_gain: ANALOGUE_GAIN_RANGE.unity as u16,
            digital_gain: DIGITAL_GAIN_RANGE.unity as u16,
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

    /// Active logical analogue gain (`128..=2047`, `128` = `1.0x`).
    pub const fn analogue_gain(&self) -> u16 {
        self.analogue_gain
    }

    /// Active digital gain register value (`1..=0x7fff`, `0x800` = `1.0x`).
    pub const fn digital_gain(&self) -> u16 {
        self.digital_gain
    }

    /// Pure-integer active frame rate in tenths of a hertz (`Hz * 10`), if a mode is configured.
    pub fn frame_rate_hz_x10(&self) -> Option<u32> {
        self.mode().map(|m| m.frame_rate_hz_x10(self.frame_length))
    }

    /// Pure-integer active frame period in microseconds, if a mode is configured.
    pub fn frame_period_us(&self) -> Option<u32> {
        self.mode().map(|m| m.frame_period_us(self.frame_length))
    }

    /// Maximum safe exposure in microseconds within the active frame period minus
    /// `vblank_guard_us` and `EXPOSURE_MARGIN`, if a mode is configured.
    pub fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        self.mode()
            .map(|m| m.max_exposure_us(self.frame_length, vblank_guard_us))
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

impl<B> SensorTimingInfo for Ov4688I2c<B> {
    fn clock_profile(&self) -> SensorClockProfile {
        let Some(entry) = self.mode() else {
            return SensorClockProfile::ZERO;
        };
        // Core pixel clock = 24 MHz * 20 = 480 MHz (`pixel_rate = 480_000_000`).
        SensorClockProfile {
            xclk_hz: XVCLK_HZ,
            pll_mult: 20,
            pll_prediv: 1,
            pll_sysdiv: 1,
            hts: entry.hts_pixels as u16,
            vts: self.frame_length.min(u16::MAX as u32) as u16,
            active_height: entry.height,
            bpp: BIT_DEPTH,
            lanes: LANES,
        }
    }
}

impl<B: I2c> Ov4688I2c<B> {
    /// Non-destructively verifies that the chip ID matches [`CHIP_ID_EXPECTED`] (`0x4688`).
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
        let logical_gain = ANALOGUE_GAIN_RANGE.unity as u16;
        let physical_gain = map_analogue_gain(u32::from(logical_gain));
        let digital_gain = DIGITAL_GAIN_RANGE.unity as u16;

        self.write_reg(MODE_SELECT, STANDBY)?;
        self.write_reg(
            MIPI_CTRL00,
            if self.continuous_clock {
                0
            } else {
                GATED_CLOCK
            },
        )?;
        for &(register, value) in COMMON_REGS {
            self.write_reg(register, value)?;
        }
        for &(register, value) in TIMING_REGS {
            self.write_reg(register, value)?;
        }
        for &(register, value) in BLC_ANCHOR_REGS {
            self.write_reg(register, value)?;
        }

        let (f1, f2) = format_regs(self.flip_horizontal, self.flip_vertical);
        self.write_reg(FORMAT1, f1)?;
        self.write_reg(FORMAT2, f2)?;

        self.write_multi(LINE_LENGTH, entry.hts_reg(), 2)?;
        self.write_multi(FRAME_LENGTH, frame_length, 2)?;
        self.write_multi(EXPOSURE, exposure, 3)?;
        self.write_multi(ANALOGUE_GAIN, u32::from(physical_gain), 2)?;
        self.write_multi(DIGITAL_GAIN, u32::from(digital_gain), 2)?;

        let pat = Self::pattern_reg(self.test_pattern)?;
        self.write_reg(TEST_PATTERN, pat)?;

        self.mode_index = Some(mode_index);
        self.frame_length = frame_length;
        self.exposure = exposure;
        self.analogue_gain = logical_gain;
        self.digital_gain = digital_gain;
        Ok(entry)
    }

    /// Starts rolling-shutter streaming (`MODE_SELECT = STREAMING`).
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
        let raw = entry.exposure_us_to_raw(exposure_us);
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
        let raw = entry.budget_capped_exposure_raw(self.frame_length, desired_us, vblank_guard_us);
        self.set_exposure_raw(raw)
    }

    /// Sets linear logical analogue gain (`128..=2047`, clamped), writing the mapped physical
    /// sensor gain code to `0x3508..=0x3509` and returning that physical register value.
    pub fn set_analogue_gain(&mut self, logical: u16) -> Result<u16> {
        let clamped = logical.clamp(
            ANALOGUE_GAIN_RANGE.min as u16,
            ANALOGUE_GAIN_RANGE.max as u16,
        );
        let physical = map_analogue_gain(u32::from(clamped));
        self.write_multi(ANALOGUE_GAIN, u32::from(physical), 2)?;
        self.analogue_gain = clamped;
        Ok(physical)
    }

    /// Sets analogue gain from Q8.8 fixed-point (`256` = `1.0x`), returning the physical sensor
    /// gain register value written to `0x3508..=0x3509`.
    pub fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analogue_gain(gain_q8_to_logical(gain_q8))
    }

    /// Sets hardware digital gain (`1..=0x7fff`, unity `0x800`, clamped) in `0x352a..=0x352b`.
    pub fn set_digital_gain(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DIGITAL_GAIN_RANGE.min as u16, DIGITAL_GAIN_RANGE.max as u16);
        self.write_multi(DIGITAL_GAIN, u32::from(clamped), 2)?;
        self.digital_gain = clamped;
        Ok(clamped)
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
            .frame_length_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_frame_length(lines)?;
        Ok(entry.frame_rate_hz_x10(applied))
    }

    /// Atomically updates exposure and analogue gain under Group 0 hold (`0x3208`: `0x00` ->
    /// writes -> `0x10` -> `0xa0`) so both latch on the same frame.
    ///
    /// Returns `(exposure_raw, physical_gain_reg)`.
    pub fn set_exposure_gain_atomic(
        &mut self,
        exposure_raw: u32,
        logical_gain: u16,
    ) -> Result<(u32, u16)> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let exp = exposure_raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        let clamped_gain = logical_gain.clamp(
            ANALOGUE_GAIN_RANGE.min as u16,
            ANALOGUE_GAIN_RANGE.max as u16,
        );
        let physical = map_analogue_gain(u32::from(clamped_gain));
        self.write_reg(GROUP_ACCESS, GROUP_HOLD_START)?;
        let body = self
            .write_multi(EXPOSURE, exp, 3)
            .and_then(|()| self.write_multi(ANALOGUE_GAIN, u32::from(physical), 2))
            .and_then(|()| self.write_reg(GROUP_ACCESS, GROUP_HOLD_END));
        if let Err(err) = body {
            let _ = self.write_reg(GROUP_ACCESS, GROUP_HOLD_END);
            return Err(err);
        }
        self.write_reg(GROUP_ACCESS, GROUP_LAUNCH)?;
        self.exposure = exp;
        self.analogue_gain = clamped_gain;
        Ok((exp, physical))
    }

    /// Updates horizontal mirror (`FORMAT2`, inverted polarity) and vertical flip (`FORMAT1`).
    pub fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let (f1, f2) = format_regs(horizontal, vertical);
        self.write_reg(FORMAT1, f1)?;
        self.write_reg(FORMAT2, f2)?;
        self.flip_horizontal = horizontal;
        self.flip_vertical = vertical;
        Ok(())
    }

    /// Enables or disables horizontal flip in `FORMAT2` (inverted polarity), preserving vertical
    /// flip.
    pub fn set_hflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(flip, self.flip_vertical)
    }

    /// Enables or disables vertical flip in `FORMAT1`, preserving horizontal flip.
    pub fn set_vflip(&mut self, flip: bool) -> Result<()> {
        self.set_flips(self.flip_horizontal, flip)
    }

    /// Selects test pattern `0` (disabled) or `1..=4` ([`TEST_PATTERNS`]).
    pub fn set_test_pattern(&mut self, pattern: u8) -> Result<()> {
        let reg_val = Self::pattern_reg(pattern)?;
        self.write_reg(TEST_PATTERN, reg_val)?;
        self.test_pattern = pattern;
        Ok(())
    }

    /// Writes one register via [`write`] (refuses [`OTP_PROGRAM`] with `INVALID_ARGUMENT`).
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

/// Async twin of [`write`] (refuses [`OTP_PROGRAM`] with [`Status::INVALID_ARGUMENT`]).
#[cfg(feature = "async")]
pub async fn write_async<B: lemnos_hal::asynch::i2c::I2c>(
    bus: &mut B,
    address: u8,
    register: u16,
    value: u8,
) -> Result<()> {
    if register == OTP_PROGRAM {
        return Err(Status::INVALID_ARGUMENT);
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
impl<B: lemnos_hal::asynch::i2c::I2c> Ov4688I2c<B> {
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
        let logical_gain = ANALOGUE_GAIN_RANGE.unity as u16;
        let physical_gain = map_analogue_gain(u32::from(logical_gain));
        let digital_gain = DIGITAL_GAIN_RANGE.unity as u16;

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
        for &(register, value) in COMMON_REGS {
            self.write_reg_async(register, value).await?;
        }
        for &(register, value) in TIMING_REGS {
            self.write_reg_async(register, value).await?;
        }
        for &(register, value) in BLC_ANCHOR_REGS {
            self.write_reg_async(register, value).await?;
        }

        let (f1, f2) = format_regs(self.flip_horizontal, self.flip_vertical);
        self.write_reg_async(FORMAT1, f1).await?;
        self.write_reg_async(FORMAT2, f2).await?;

        self.write_multi_async(LINE_LENGTH, entry.hts_reg(), 2)
            .await?;
        self.write_multi_async(FRAME_LENGTH, frame_length, 2)
            .await?;
        self.write_multi_async(EXPOSURE, exposure, 3).await?;
        self.write_multi_async(ANALOGUE_GAIN, u32::from(physical_gain), 2)
            .await?;
        self.write_multi_async(DIGITAL_GAIN, u32::from(digital_gain), 2)
            .await?;

        let pat = Self::pattern_reg(self.test_pattern)?;
        self.write_reg_async(TEST_PATTERN, pat).await?;

        self.mode_index = Some(mode_index);
        self.frame_length = frame_length;
        self.exposure = exposure;
        self.analogue_gain = logical_gain;
        self.digital_gain = digital_gain;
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
        let raw = entry.exposure_us_to_raw(exposure_us);
        self.set_exposure_raw_async(raw).await
    }

    /// Async twin of [`set_budget_capped_exposure_us`](Self::set_budget_capped_exposure_us).
    pub async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        let entry = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let raw = entry.budget_capped_exposure_raw(self.frame_length, desired_us, vblank_guard_us);
        self.set_exposure_raw_async(raw).await
    }

    /// Async twin of [`set_analogue_gain`](Self::set_analogue_gain).
    pub async fn set_analogue_gain_async(&mut self, logical: u16) -> Result<u16> {
        let clamped = logical.clamp(
            ANALOGUE_GAIN_RANGE.min as u16,
            ANALOGUE_GAIN_RANGE.max as u16,
        );
        let physical = map_analogue_gain(u32::from(clamped));
        self.write_multi_async(ANALOGUE_GAIN, u32::from(physical), 2)
            .await?;
        self.analogue_gain = clamped;
        Ok(physical)
    }

    /// Async twin of [`set_gain_q8`](Self::set_gain_q8).
    pub async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        self.set_analogue_gain_async(gain_q8_to_logical(gain_q8))
            .await
    }

    /// Async twin of [`set_digital_gain`](Self::set_digital_gain).
    pub async fn set_digital_gain_async(&mut self, code: u16) -> Result<u16> {
        let clamped = code.clamp(DIGITAL_GAIN_RANGE.min as u16, DIGITAL_GAIN_RANGE.max as u16);
        self.write_multi_async(DIGITAL_GAIN, u32::from(clamped), 2)
            .await?;
        self.digital_gain = clamped;
        Ok(clamped)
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
            .frame_length_for_fps_x10(fps_x10)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let applied = self.set_frame_length_async(lines).await?;
        Ok(entry.frame_rate_hz_x10(applied))
    }

    /// Async twin of [`set_exposure_gain_atomic`](Self::set_exposure_gain_atomic).
    pub async fn set_exposure_gain_atomic_async(
        &mut self,
        exposure_raw: u32,
        logical_gain: u16,
    ) -> Result<(u32, u16)> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let exp = exposure_raw.clamp(EXPOSURE_MIN, exposure_max(self.frame_length));
        let clamped_gain = logical_gain.clamp(
            ANALOGUE_GAIN_RANGE.min as u16,
            ANALOGUE_GAIN_RANGE.max as u16,
        );
        let physical = map_analogue_gain(u32::from(clamped_gain));
        self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_START).await?;
        let res = async {
            self.write_multi_async(EXPOSURE, exp, 3).await?;
            self.write_multi_async(ANALOGUE_GAIN, u32::from(physical), 2)
                .await?;
            self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_END).await
        }
        .await;
        if let Err(err) = res {
            let _ = self.write_reg_async(GROUP_ACCESS, GROUP_HOLD_END).await;
            return Err(err);
        }
        self.write_reg_async(GROUP_ACCESS, GROUP_LAUNCH).await?;
        self.exposure = exp;
        self.analogue_gain = clamped_gain;
        Ok((exp, physical))
    }

    /// Async twin of [`set_flips`](Self::set_flips).
    pub async fn set_flips_async(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let _ = self.mode().ok_or(Status::FAILED_PRECONDITION)?;
        let (f1, f2) = format_regs(horizontal, vertical);
        self.write_reg_async(FORMAT1, f1).await?;
        self.write_reg_async(FORMAT2, f2).await?;
        self.flip_horizontal = horizontal;
        self.flip_vertical = vertical;
        Ok(())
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

impl<B: I2c> CameraControl for Ov4688I2c<B> {
    fn stream_on(&mut self) -> Result<()> {
        Ov4688I2c::stream_on(self)
    }

    fn stream_off(&mut self) -> Result<()> {
        Ov4688I2c::stream_off(self)
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        Ov4688I2c::set_exposure_us(self, exposure_us)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        Ov4688I2c::set_gain_q8(self, gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        Ov4688I2c::set_frame_rate_hz_x10(self, fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        Ov4688I2c::set_hflip(self, flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        Ov4688I2c::set_vflip(self, flip)
    }
}

impl<B: I2c> BudgetCappedExposure for Ov4688I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov4688I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov4688I2c::max_exposure_us(self, vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov4688I2c::set_budget_capped_exposure_us(self, desired_us, vblank_guard_us)
    }
}

impl<B: I2c> FrameRateVtsControl for Ov4688I2c<B> {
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
        Ov4688I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us),
            None => 0,
        }
    }

    fn set_vts(&mut self, vts: u16) -> Result<u16> {
        Ov4688I2c::set_frame_length(self, u32::from(vts))
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncCameraControl for Ov4688I2c<B> {
    async fn stream_on_async(&mut self) -> Result<()> {
        Ov4688I2c::stream_on_async(self).await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        Ov4688I2c::stream_off_async(self).await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        Ov4688I2c::set_exposure_us_async(self, exposure_us).await
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        Ov4688I2c::set_gain_q8_async(self, gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        Ov4688I2c::set_frame_rate_hz_x10_async(self, fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        Ov4688I2c::set_hflip_async(self, flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        Ov4688I2c::set_vflip_async(self, flip).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncBudgetCappedExposure for Ov4688I2c<B> {
    fn frame_period_us(&self) -> Option<u32> {
        Ov4688I2c::frame_period_us(self)
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        Ov4688I2c::max_exposure_us(self, vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        Ov4688I2c::set_budget_capped_exposure_us_async(self, desired_us, vblank_guard_us).await
    }
}

#[cfg(feature = "async")]
impl<B: lemnos_hal::asynch::i2c::I2c> AsyncFrameRateVtsControl for Ov4688I2c<B> {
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
        Ov4688I2c::frame_period_us(self).unwrap_or(0)
    }

    fn vts_for_target_period_us(&self, target_period_us: u32) -> u16 {
        match self.mode() {
            Some(entry) => entry.vts_for_target_period_us(target_period_us),
            None => 0,
        }
    }

    async fn set_vts_async(&mut self, vts: u16) -> Result<u16> {
        Ov4688I2c::set_frame_length_async(self, u32::from(vts))
            .await
            .map(|applied| applied.min(u16::MAX as u32) as u16)
    }
}
