//! Generic, board-agnostic Analog Devices ADXL345 3-axis digital accelerometer driver over I2C
//! (`0x53` with `ALT ADDRESS` low, `0x1D` with `ALT ADDRESS` high).
//!
//! Status: `untested on board`.
//!
//! Register map (`0x00`, `0x1D..=0x39`), fixed device ID (`0xE5`), 7-bit I2C addresses (`0x53` /
//! `0x1D`), measurement ranges (`±2g`, `±4g`, `±8g`, `±16g`), full-resolution mode, 16 output data
//! rates (`0.10 Hz..=3200 Hz` plus low-power mode for `12.5..=400 Hz`), 32-sample hardware FIFO
//! (`Bypass`, `Fifo`, `Stream`, `Trigger`), single/double tap, activity/inactivity, free-fall,
//! user offset trim, self-test, power-saving modes, and interrupt routing follow the Analog
//! Devices ADXL345 Datasheet (Rev. G).
//!
//! Raw signed 16-bit right-justified little-endian counts (`DATAX0..=DATAZ1`) are converted to
//! signed integer milli-g (`mg`) using pure 32-bit integer arithmetic with zero floating-point
//! operations, zero 64-bit divisions, and zero steady-state allocations. Full-resolution mode
//! uses the datasheet nominal `4 mg/LSB` scale factor across all ranges (`3.9 mg/LSB` typical in
//! Table 1); 10-bit fixed-resolution mode uses `4`, `8`, `16`, and `32 mg/LSB` for `±2g`, `±4g`,
//! `±8g`, and `±16g` respectively (`4 << range_bits`).
//!
//! Implements [`Accelerometer`] (and [`AsyncAccelerometer`] under `feature = "async"`).

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_accel::AsyncAccelerometer;
pub use lemnos_contract_accel::{AccelSample, Accelerometer};
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address with `ALT ADDRESS` (`SDO`) tied low (`1010011b`).
pub const DEFAULT_ADDRESS: u8 = 0x53;
/// Alternate 7-bit I2C address with `ALT ADDRESS` (`SDO`) tied high (`0011101b`).
pub const ALT_ADDRESS: u8 = 0x1D;
/// Fixed device identifier read from [`reg::DEVID`] (`0x00`).
pub const DEVICE_ID: u8 = 0xE5;
/// Maximum number of 3-axis samples held by the hardware FIFO.
pub const FIFO_DEPTH: usize = 32;

/// Returns `true` when `address` is one of the two ADXL345 7-bit I2C addresses (`0x53` or `0x1D`).
pub const fn is_valid_address(address: u8) -> bool {
    address == DEFAULT_ADDRESS || address == ALT_ADDRESS
}

/// Analog Devices ADXL345 register addresses and bit masks (ADI ADXL345 Datasheet, Rev. G,
/// Table 19).
pub mod reg {
    /// Device ID register (read-only, fixed [`crate::DEVICE_ID`] = `0xE5`).
    pub const DEVID: u8 = 0x00;
    /// Tap threshold (unsigned, `62.5 mg/LSB`).
    pub const THRESH_TAP: u8 = 0x1D;
    /// X-axis user offset trim (signed `i8`, `15.6 mg/LSB`).
    pub const OFSX: u8 = 0x1E;
    /// Y-axis user offset trim (signed `i8`, `15.6 mg/LSB`).
    pub const OFSY: u8 = 0x1F;
    /// Z-axis user offset trim (signed `i8`, `15.6 mg/LSB`).
    pub const OFSZ: u8 = 0x20;
    /// Tap duration (unsigned, `625 µs/LSB`; `0` disables single/double tap).
    pub const DUR: u8 = 0x21;
    /// Tap latency (unsigned, `1.25 ms/LSB`; `0` disables double tap).
    pub const LATENT: u8 = 0x22;
    /// Double-tap window (unsigned, `1.25 ms/LSB`; `0` disables double tap).
    pub const WINDOW: u8 = 0x23;
    /// Activity threshold (unsigned, `62.5 mg/LSB`).
    pub const THRESH_ACT: u8 = 0x24;
    /// Inactivity threshold (unsigned, `62.5 mg/LSB`).
    pub const THRESH_INACT: u8 = 0x25;
    /// Inactivity time (unsigned, `1 s/LSB`).
    pub const TIME_INACT: u8 = 0x26;
    /// Axis enable and AC/DC coupling control for activity and inactivity detection.
    pub const ACT_INACT_CTL: u8 = 0x27;
    /// Free-fall threshold (unsigned, `62.5 mg/LSB`).
    pub const THRESH_FF: u8 = 0x28;
    /// Free-fall minimum duration (unsigned, `5 ms/LSB`).
    pub const TIME_FF: u8 = 0x29;
    /// Axis enable and suppress control for single/double tap.
    pub const TAP_AXES: u8 = 0x2A;
    /// Source of activity, sleep state, and single/double tap (read-only).
    pub const ACT_TAP_STATUS: u8 = 0x2B;
    /// Data rate and low-power mode control (reset `0x0A` = `100 Hz`).
    pub const BW_RATE: u8 = 0x2C;
    /// Power-saving features and measurement mode control (reset `0x00`, standby).
    pub const POWER_CTL: u8 = 0x2D;
    /// Interrupt enable mask (reset `0x00`).
    pub const INT_ENABLE: u8 = 0x2E;
    /// Interrupt pin mapping (`0` = `INT1`, `1` = `INT2`; reset `0x00`).
    pub const INT_MAP: u8 = 0x2F;
    /// Latched interrupt source flags (read-only; reading clears latched bits).
    pub const INT_SOURCE: u8 = 0x30;
    /// Data format, range, full-resolution, interrupt polarity, and self-test (reset `0x00`).
    pub const DATA_FORMAT: u8 = 0x31;
    /// X-axis data low byte (signed 16-bit LE when read as `DATAX0..=DATAZ1`).
    pub const DATAX0: u8 = 0x32;
    /// X-axis data high byte.
    pub const DATAX1: u8 = 0x33;
    /// Y-axis data low byte.
    pub const DATAY0: u8 = 0x34;
    /// Y-axis data high byte.
    pub const DATAY1: u8 = 0x35;
    /// Z-axis data low byte.
    pub const DATAZ0: u8 = 0x36;
    /// Z-axis data high byte.
    pub const DATAZ1: u8 = 0x37;
    /// Hardware FIFO mode, trigger routing, and watermark samples (reset `0x00`).
    pub const FIFO_CTL: u8 = 0x38;
    /// Hardware FIFO trigger flag and stored entry count (read-only).
    pub const FIFO_STATUS: u8 = 0x39;

    // `ACT_INACT_CTL` (0x27) bit masks.
    /// Activity AC-coupled (`1`) vs DC-coupled (`0`).
    pub const ACT_ACDC: u8 = 1 << 7;
    /// Enable X-axis for activity detection.
    pub const ACT_X_EN: u8 = 1 << 6;
    /// Enable Y-axis for activity detection.
    pub const ACT_Y_EN: u8 = 1 << 5;
    /// Enable Z-axis for activity detection.
    pub const ACT_Z_EN: u8 = 1 << 4;
    /// Inactivity AC-coupled (`1`) vs DC-coupled (`0`).
    pub const INACT_ACDC: u8 = 1 << 3;
    /// Enable X-axis for inactivity detection.
    pub const INACT_X_EN: u8 = 1 << 2;
    /// Enable Y-axis for inactivity detection.
    pub const INACT_Y_EN: u8 = 1 << 1;
    /// Enable Z-axis for inactivity detection.
    pub const INACT_Z_EN: u8 = 1 << 0;

    // `TAP_AXES` (0x2A) bit masks.
    /// Suppress double tap if acceleration exceeds `THRESH_TAP` between taps.
    pub const TAP_SUPPRESS: u8 = 1 << 3;
    /// Enable X-axis for tap detection.
    pub const TAP_X_EN: u8 = 1 << 2;
    /// Enable Y-axis for tap detection.
    pub const TAP_Y_EN: u8 = 1 << 1;
    /// Enable Z-axis for tap detection.
    pub const TAP_Z_EN: u8 = 1 << 0;
    /// Valid writable bits in `TAP_AXES` (`bits 3..=0`).
    pub const TAP_AXES_MASK: u8 = 0x0F;

    // `ACT_TAP_STATUS` (0x2B) bit masks.
    /// X-axis triggered the activity event.
    pub const ACT_X_SOURCE: u8 = 1 << 6;
    /// Y-axis triggered the activity event.
    pub const ACT_Y_SOURCE: u8 = 1 << 5;
    /// Z-axis triggered the activity event.
    pub const ACT_Z_SOURCE: u8 = 1 << 4;
    /// Device is currently asleep.
    pub const ASLEEP: u8 = 1 << 3;
    /// X-axis triggered the tap event.
    pub const TAP_X_SOURCE: u8 = 1 << 2;
    /// Y-axis triggered the tap event.
    pub const TAP_Y_SOURCE: u8 = 1 << 1;
    /// Z-axis triggered the tap event.
    pub const TAP_Z_SOURCE: u8 = 1 << 0;

    // `BW_RATE` (0x2C) bit masks.
    /// Reduced-power mode (`1`, valid for `12.5..=400 Hz`).
    pub const BW_LOW_POWER: u8 = 1 << 4;
    /// Output data rate code field (`bits 3..=0`).
    pub const BW_RATE_MASK: u8 = 0x0F;

    // `POWER_CTL` (0x2D) bit masks.
    /// Serially link activity and inactivity detection (`Link`, bit 5).
    pub const POWER_LINK: u8 = 1 << 5;
    /// Automatically enter sleep on inactivity (`AUTO_SLEEP`, bit 4; requires `POWER_LINK`).
    pub const POWER_AUTO_SLEEP: u8 = 1 << 4;
    /// Measurement mode (`1`) vs standby mode (`0`) (`Measure`, bit 3).
    pub const POWER_MEASURE: u8 = 1 << 3;
    /// Sleep mode (`1`, samples at `Wakeup` rate) vs normal (`0`) (`Sleep`, bit 2).
    pub const POWER_SLEEP: u8 = 1 << 2;
    /// Sleep wakeup rate field (`bits 1..=0`).
    pub const POWER_WAKEUP_MASK: u8 = 0x03;

    // `INT_ENABLE` (0x2E), `INT_MAP` (0x2F), `INT_SOURCE` (0x30) bit masks.
    /// New data available.
    pub const INT_DATA_READY: u8 = 1 << 7;
    /// Single-tap event detected.
    pub const INT_SINGLE_TAP: u8 = 1 << 6;
    /// Double-tap event detected.
    pub const INT_DOUBLE_TAP: u8 = 1 << 5;
    /// Activity threshold exceeded.
    pub const INT_ACTIVITY: u8 = 1 << 4;
    /// Inactivity threshold met for `TIME_INACT`.
    pub const INT_INACTIVITY: u8 = 1 << 3;
    /// Free-fall threshold met for `TIME_FF`.
    pub const INT_FREE_FALL: u8 = 1 << 2;
    /// FIFO reached watermark sample count.
    pub const INT_WATERMARK: u8 = 1 << 1;
    /// New data replaced unread sample.
    pub const INT_OVERRUN: u8 = 1 << 0;

    // `DATA_FORMAT` (0x31) bit masks.
    /// Apply electrostatic self-test force (`SELF_TEST`, bit 7).
    pub const FORMAT_SELF_TEST: u8 = 1 << 7;
    /// 3-wire SPI mode (`SPI`, bit 6; unused over I2C).
    pub const FORMAT_SPI_3WIRE: u8 = 1 << 6;
    /// Active-low interrupts (`1`) vs active-high (`0`) (`INT_INVERT`, bit 5).
    pub const FORMAT_INT_INVERT: u8 = 1 << 5;
    /// Full-resolution mode (`1` = fixed `4 mg/LSB` nominal across all ranges) (`FULL_RES`, bit 3).
    pub const FORMAT_FULL_RES: u8 = 1 << 3;
    /// Left-justified (`1`) vs right-justified sign-extended (`0`) (`Justify`, bit 2).
    pub const FORMAT_JUSTIFY_LEFT: u8 = 1 << 2;
    /// Measurement range field (`bits 1..=0`).
    pub const FORMAT_RANGE_MASK: u8 = 0x03;

    // `FIFO_CTL` (0x38) bit masks.
    /// Bit shift for the 2-bit FIFO mode field (`bits 7..=6`).
    pub const FIFO_MODE_SHIFT: u8 = 6;
    /// FIFO mode field mask (`bits 7..=6`).
    pub const FIFO_MODE_MASK: u8 = 0xC0;
    /// Link FIFO trigger event to `INT2` (`1`) vs `INT1` (`0`) (`Trigger`, bit 5).
    pub const FIFO_TRIGGER_INT2: u8 = 1 << 5;
    /// Watermark / trigger sample threshold mask (`bits 4..=0`, `0..=31`).
    pub const FIFO_SAMPLES_MASK: u8 = 0x1F;

    // `FIFO_STATUS` (0x39) bit masks.
    /// FIFO trigger event occurred (`FIFO_TRIG`, bit 7).
    pub const FIFO_TRIG: u8 = 1 << 7;
    /// Number of samples currently stored in the FIFO (`bits 5..=0`, `0..=32`).
    pub const FIFO_ENTRIES_MASK: u8 = 0x3F;
}

/// Full-scale acceleration measurement range (`DATA_FORMAT[1:0]`, ADI ADXL345 Rev. G, Table 21).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Range {
    /// `±2g` (`0b00`, power-on default).
    #[default]
    G2 = 0x00,
    /// `±4g` (`0b01`).
    G4 = 0x01,
    /// `±8g` (`0b10`).
    G8 = 0x02,
    /// `±16g` (`0b11`).
    G16 = 0x03,
}

impl Range {
    /// Encodes the 2-bit range field (`DATA_FORMAT[1:0]`).
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Returns the nominal integer scale factor in milli-g per LSB (`mg/LSB`).
    ///
    /// Per ADI ADXL345 Rev. G Table 1:
    /// - When `full_res` is `true`, resolution grows with range (10/11/12/13 bits) so the scale
    ///   factor stays at `4 mg/LSB` nominal (`3.9 mg/LSB` typical) for all ranges.
    /// - When `full_res` is `false` (10-bit fixed resolution), the nominal scale factor is
    ///   `4 << range_bits` (`4`, `8`, `16`, or `32 mg/LSB` for `±2g`, `±4g`, `±8g`, `±16g`).
    pub const fn mg_per_lsb(self, full_res: bool) -> i32 {
        if full_res { 4 } else { 4 << (self as u8) }
    }
}

/// Output data rate codes (`BW_RATE[3:0]`, ADI ADXL345 Rev. G, Table 7 & Table 8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OutputDataRate {
    /// `0.10 Hz` (bandwidth `0.05 Hz`).
    Hz0_10 = 0x00,
    /// `0.20 Hz` (bandwidth `0.10 Hz`).
    Hz0_20 = 0x01,
    /// `0.39 Hz` (bandwidth `0.20 Hz`).
    Hz0_39 = 0x02,
    /// `0.78 Hz` (bandwidth `0.39 Hz`).
    Hz0_78 = 0x03,
    /// `1.56 Hz` (bandwidth `0.78 Hz`).
    Hz1_56 = 0x04,
    /// `3.13 Hz` (bandwidth `1.56 Hz`).
    Hz3_13 = 0x05,
    /// `6.25 Hz` (bandwidth `3.13 Hz`).
    Hz6_25 = 0x06,
    /// `12.5 Hz` (bandwidth `6.25 Hz`; supports low-power mode).
    Hz12_5 = 0x07,
    /// `25 Hz` (bandwidth `12.5 Hz`; supports low-power mode).
    Hz25 = 0x08,
    /// `50 Hz` (bandwidth `25 Hz`; supports low-power mode).
    Hz50 = 0x09,
    /// `100 Hz` (bandwidth `50 Hz`, power-on default; supports low-power mode).
    #[default]
    Hz100 = 0x0A,
    /// `200 Hz` (bandwidth `100 Hz`; supports low-power mode).
    Hz200 = 0x0B,
    /// `400 Hz` (bandwidth `200 Hz`; supports low-power mode).
    Hz400 = 0x0C,
    /// `800 Hz` (bandwidth `400 Hz`).
    Hz800 = 0x0D,
    /// `1600 Hz` (bandwidth `800 Hz`).
    Hz1600 = 0x0E,
    /// `3200 Hz` (bandwidth `1600 Hz`).
    Hz3200 = 0x0F,
}

impl OutputDataRate {
    /// Returns `true` if `LOW_POWER` (`BW_RATE` bit 4) is supported at this rate
    /// (`12.5..=400 Hz`, ADI ADXL345 Rev. G, Table 8).
    pub const fn supports_low_power(self) -> bool {
        let code = self as u8;
        code >= (Self::Hz12_5 as u8) && code <= (Self::Hz400 as u8)
    }

    /// Encodes [`reg::BW_RATE`].
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `low_power` is `true` for a rate outside
    /// `12.5..=400 Hz`.
    pub const fn encode_bw_rate(self, low_power: bool) -> Result<u8> {
        if low_power && !self.supports_low_power() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let lp = if low_power { reg::BW_LOW_POWER } else { 0 };
        Ok(lp | (self as u8))
    }
}

/// Reading frequency while in sleep mode (`POWER_CTL[1:0]`, ADI ADXL345 Rev. G, Table 20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum WakeupRate {
    /// `8 Hz` (power-on default).
    #[default]
    Hz8 = 0b00,
    /// `4 Hz`.
    Hz4 = 0b01,
    /// `2 Hz`.
    Hz2 = 0b10,
    /// `1 Hz`.
    Hz1 = 0b11,
}

/// Power control settings for [`reg::POWER_CTL`] (`0x2D`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct PowerConfig {
    /// Serially link activity and inactivity detection (`Link`, bit 5).
    pub link: bool,
    /// Automatically enter sleep on inactivity (`AUTO_SLEEP`, bit 4; requires `link = true`).
    pub auto_sleep: bool,
    /// Measurement mode (`true`) vs standby mode (`false`) (`Measure`, bit 3).
    pub measure: bool,
    /// Sleep mode (`true`) vs normal mode (`false`) (`Sleep`, bit 2).
    pub sleep: bool,
    /// Sampling rate while asleep (`Wakeup`, bits `1:0`).
    pub wakeup: WakeupRate,
}

impl PowerConfig {
    /// Encodes the [`reg::POWER_CTL`] register byte.
    pub const fn encode(self) -> u8 {
        let link = if self.link { reg::POWER_LINK } else { 0 };
        let auto_sleep = if self.auto_sleep {
            reg::POWER_AUTO_SLEEP
        } else {
            0
        };
        let measure = if self.measure { reg::POWER_MEASURE } else { 0 };
        let sleep = if self.sleep { reg::POWER_SLEEP } else { 0 };
        link | auto_sleep | measure | sleep | (self.wakeup as u8)
    }
}

/// Hardware FIFO operating mode (`FIFO_CTL[7:6]`, ADI ADXL345 Rev. G, Table 22).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FifoMode {
    /// FIFO bypassed (`0b00`, power-on default).
    #[default]
    Bypass = 0b00,
    /// Collects up to 32 values, then stops until read (`0b01`).
    Fifo = 0b01,
    /// Holds latest 32 values, overwriting oldest when full (`0b10`).
    Stream = 0b10,
    /// Retains samples before trigger event, then collects up to `samples` after trigger (`0b11`).
    Trigger = 0b11,
}

/// Hardware FIFO control configuration (`FIFO_CTL`, `0x38`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FifoConfig {
    /// FIFO operating mode (`FIFO_MODE[1:0]`).
    pub mode: FifoMode,
    /// Route trigger event to `INT2` (`true`) or `INT1` (`false`) (`Trigger`, bit 5).
    pub trigger_int2: bool,
    /// Watermark / trigger sample threshold (`0..=31`, `Samples[4:0]`).
    pub samples: u8,
}

impl FifoConfig {
    /// Encodes the [`reg::FIFO_CTL`] register byte.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `samples > 31`.
    pub const fn encode(self) -> Result<u8> {
        if self.samples > reg::FIFO_SAMPLES_MASK {
            return Err(Status::INVALID_ARGUMENT);
        }
        let trig = if self.trigger_int2 {
            reg::FIFO_TRIGGER_INT2
        } else {
            0
        };
        Ok(((self.mode as u8) << reg::FIFO_MODE_SHIFT) | trig | self.samples)
    }
}

/// Decoded hardware FIFO status (`FIFO_STATUS`, `0x39`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FifoStatus {
    /// `true` if a trigger event has occurred (`FIFO_TRIG`, bit 7).
    pub triggered: bool,
    /// Number of samples currently stored in the FIFO (`0..=32`, `Entries[5:0]`).
    pub entries: u8,
}

impl FifoStatus {
    /// Decodes a raw [`reg::FIFO_STATUS`] byte.
    pub const fn from_raw(raw: u8) -> Self {
        Self {
            triggered: (raw & reg::FIFO_TRIG) != 0,
            entries: raw & reg::FIFO_ENTRIES_MASK,
        }
    }
}

/// Single- and double-tap detection parameters (`THRESH_TAP`, `DUR`, `LATENT`, `WINDOW`,
/// `TAP_AXES`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TapConfig {
    /// Tap threshold (`THRESH_TAP`, `62.5 mg/LSB`).
    pub threshold: u8,
    /// Maximum tap duration (`DUR`, `625 µs/LSB`; `0` disables tap detection).
    pub duration: u8,
    /// Latency before double-tap window (`LATENT`, `1.25 ms/LSB`; `0` disables double tap).
    pub latent: u8,
    /// Double-tap detection window (`WINDOW`, `1.25 ms/LSB`; `0` disables double tap).
    pub window: u8,
    /// `TAP_AXES` bitmask (`TAP_SUPPRESS`, `TAP_X_EN`, `TAP_Y_EN`, `TAP_Z_EN`; bits `3:0` only).
    pub axes_mask: u8,
}

/// Activity and inactivity detection parameters (`THRESH_ACT`, `THRESH_INACT`, `TIME_INACT`,
/// `ACT_INACT_CTL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ActivityConfig {
    /// Activity threshold (`THRESH_ACT`, `62.5 mg/LSB`).
    pub act_threshold: u8,
    /// Inactivity threshold (`THRESH_INACT`, `62.5 mg/LSB`).
    pub inact_threshold: u8,
    /// Inactivity time (`TIME_INACT`, `1 s/LSB`).
    pub inact_time_s: u8,
    /// `ACT_INACT_CTL` bitmask (`ACT_ACDC`, `ACT_*_EN`, `INACT_ACDC`, `INACT_*_EN`).
    pub act_inact_ctl: u8,
}

/// Free-fall detection parameters (`THRESH_FF`, `TIME_FF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FreefallConfig {
    /// Free-fall threshold (`THRESH_FF`, `62.5 mg/LSB`; datasheet recommends `0x05..=0x09`).
    pub threshold: u8,
    /// Free-fall minimum duration (`TIME_FF`, `5 ms/LSB`; datasheet recommends `0x14..=0x46`).
    pub time: u8,
}

/// Interrupt flags read from [`reg::INT_SOURCE`] (`0x30`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IntFlags(pub u8);

impl IntFlags {
    /// Returns the raw [`reg::INT_SOURCE`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 7: new data available.
    pub const fn data_ready(self) -> bool {
        (self.0 & reg::INT_DATA_READY) != 0
    }

    /// Bit 6: single-tap event detected.
    pub const fn single_tap(self) -> bool {
        (self.0 & reg::INT_SINGLE_TAP) != 0
    }

    /// Bit 5: double-tap event detected.
    pub const fn double_tap(self) -> bool {
        (self.0 & reg::INT_DOUBLE_TAP) != 0
    }

    /// Bit 4: activity detected.
    pub const fn activity(self) -> bool {
        (self.0 & reg::INT_ACTIVITY) != 0
    }

    /// Bit 3: inactivity detected.
    pub const fn inactivity(self) -> bool {
        (self.0 & reg::INT_INACTIVITY) != 0
    }

    /// Bit 2: free-fall detected.
    pub const fn free_fall(self) -> bool {
        (self.0 & reg::INT_FREE_FALL) != 0
    }

    /// Bit 1: FIFO watermark reached.
    pub const fn watermark(self) -> bool {
        (self.0 & reg::INT_WATERMARK) != 0
    }

    /// Bit 0: sample overrun occurred.
    pub const fn overrun(self) -> bool {
        (self.0 & reg::INT_OVERRUN) != 0
    }
}

/// Source flags read from [`reg::ACT_TAP_STATUS`] (`0x2B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ActTapStatus(pub u8);

impl ActTapStatus {
    /// Returns the raw [`reg::ACT_TAP_STATUS`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 6: X-axis caused the activity event.
    pub const fn act_x(self) -> bool {
        (self.0 & reg::ACT_X_SOURCE) != 0
    }

    /// Bit 5: Y-axis caused the activity event.
    pub const fn act_y(self) -> bool {
        (self.0 & reg::ACT_Y_SOURCE) != 0
    }

    /// Bit 4: Z-axis caused the activity event.
    pub const fn act_z(self) -> bool {
        (self.0 & reg::ACT_Z_SOURCE) != 0
    }

    /// Bit 3: device is in sleep mode.
    pub const fn asleep(self) -> bool {
        (self.0 & reg::ASLEEP) != 0
    }

    /// Bit 2: X-axis caused the tap event.
    pub const fn tap_x(self) -> bool {
        (self.0 & reg::TAP_X_SOURCE) != 0
    }

    /// Bit 1: Y-axis caused the tap event.
    pub const fn tap_y(self) -> bool {
        (self.0 & reg::TAP_Y_SOURCE) != 0
    }

    /// Bit 0: Z-axis caused the tap event.
    pub const fn tap_z(self) -> bool {
        (self.0 & reg::TAP_Z_SOURCE) != 0
    }
}

/// Configuration passed to [`Adxl345::init`].
///
/// [`Default`] selects `Range::G2`, `full_res = true` (`4 mg/LSB`), `OutputDataRate::Hz100`,
/// `low_power = false`, active-high interrupts (`int_invert = false`), and `FifoMode::Bypass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccelConfig {
    /// Full-scale range (`DATA_FORMAT[1:0]`).
    pub range: Range,
    /// Full-resolution mode (`DATA_FORMAT.FULL_RES`, `4 mg/LSB` nominal across all ranges).
    pub full_res: bool,
    /// Output data rate (`BW_RATE[3:0]`).
    pub odr: OutputDataRate,
    /// Reduced-power mode (`BW_RATE.LOW_POWER`, valid only for `12.5..=400 Hz`).
    pub low_power: bool,
    /// Active-low interrupt pins (`DATA_FORMAT.INT_INVERT`).
    pub int_invert: bool,
    /// Hardware FIFO configuration (`FIFO_CTL`).
    pub fifo: FifoConfig,
}

impl AccelConfig {
    /// Creates the default configuration: `±2g`, full-resolution (`4 mg/LSB`), `100 Hz`, normal
    /// power, active-high interrupts, and FIFO bypass mode.
    pub const fn new() -> Self {
        Self {
            range: Range::G2,
            full_res: true,
            odr: OutputDataRate::Hz100,
            low_power: false,
            int_invert: false,
            fifo: FifoConfig {
                mode: FifoMode::Bypass,
                trigger_int2: false,
                samples: 0,
            },
        }
    }

    /// Encodes the [`reg::DATA_FORMAT`] register byte (right-justified, I2C, self-test off).
    pub const fn encode_data_format(self) -> u8 {
        let int_inv = if self.int_invert {
            reg::FORMAT_INT_INVERT
        } else {
            0
        };
        let full = if self.full_res {
            reg::FORMAT_FULL_RES
        } else {
            0
        };
        int_inv | full | self.range.bits()
    }
}

impl Default for AccelConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Decodes a 6-byte little-endian `DATAX0..=DATAZ1` burst into signed `[x, y, z]` counts.
pub const fn decode_xyz(buf: [u8; 6]) -> [i16; 3] {
    [
        i16::from_le_bytes([buf[0], buf[1]]),
        i16::from_le_bytes([buf[2], buf[3]]),
        i16::from_le_bytes([buf[4], buf[5]]),
    ]
}

/// Converts a raw signed 16-bit right-justified count to signed milli-g (`mg`) using pure 32-bit
/// integer arithmetic with zero floating-point operations and zero division.
///
/// Full-resolution mode (`full_res = true`) uses `4 mg/LSB` nominal (`3.9 mg/LSB` typical per
/// ADI ADXL345 Rev. G Table 1). Fixed 10-bit mode (`full_res = false`) uses `4 << range_bits`
/// (`4`, `8`, `16`, or `32 mg/LSB` for `±2g`, `±4g`, `±8g`, `±16g`).
///
/// Maximum intermediate magnitude: `32_768 * 32 = 1_048_576`, well within `i32`.
pub const fn raw_to_mg(raw: i16, range: Range, full_res: bool) -> i32 {
    (raw as i32) * range.mg_per_lsb(full_res)
}

/// Converts raw signed `[x, y, z]` counts to an [`AccelSample`] in milli-g (`mg`).
pub const fn raw_xyz_to_sample(raw: [i16; 3], range: Range, full_res: bool) -> AccelSample {
    AccelSample::from_mg([
        raw_to_mg(raw[0], range, full_res),
        raw_to_mg(raw[1], range, full_res),
        raw_to_mg(raw[2], range, full_res),
    ])
}

/// Generic Analog Devices ADXL345 3-axis I2C accelerometer driver.
#[derive(Debug)]
pub struct Adxl345<I> {
    bus: I,
    address: u8,
    range: Range,
    full_res: bool,
    odr: OutputDataRate,
    low_power: bool,
    data_format: u8,
    bw_rate: u8,
    power_ctl: u8,
    fifo_ctl: u8,
}

impl<I> Adxl345<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` (`0x53` or `0x1D`) with ADXL345 power-on
    /// shadow defaults, without touching hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is neither [`DEFAULT_ADDRESS`]
    /// (`0x53`) nor [`ALT_ADDRESS`] (`0x1D`).
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            range: Range::G2,
            full_res: false,
            odr: OutputDataRate::Hz100,
            low_power: false,
            data_format: 0x00,
            bw_rate: OutputDataRate::Hz100 as u8,
            power_ctl: 0x00,
            fifo_ctl: 0x00,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x53`) with power-on shadow defaults.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            range: Range::G2,
            full_res: false,
            odr: OutputDataRate::Hz100,
            low_power: false,
            data_format: 0x00,
            bw_rate: OutputDataRate::Hz100 as u8,
            power_ctl: 0x00,
            fifo_ctl: 0x00,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached full-scale measurement [`Range`].
    pub const fn range(&self) -> Range {
        self.range
    }

    /// Returns `true` when full-resolution mode (`4 mg/LSB`) is cached as enabled.
    pub const fn full_res(&self) -> bool {
        self.full_res
    }

    /// Returns the cached [`OutputDataRate`].
    pub const fn odr(&self) -> OutputDataRate {
        self.odr
    }

    /// Returns `true` when `BW_RATE.LOW_POWER` is cached as enabled.
    pub const fn low_power(&self) -> bool {
        self.low_power
    }

    /// Shadow of [`reg::DATA_FORMAT`] (`0x31`).
    pub const fn data_format_shadow(&self) -> u8 {
        self.data_format
    }

    /// Shadow of [`reg::BW_RATE`] (`0x2C`).
    pub const fn bw_rate_shadow(&self) -> u8 {
        self.bw_rate
    }

    /// Shadow of [`reg::POWER_CTL`] (`0x2D`).
    pub const fn power_ctl_shadow(&self) -> u8 {
        self.power_ctl
    }

    /// Shadow of [`reg::FIFO_CTL`] (`0x38`).
    pub const fn fifo_ctl_shadow(&self) -> u8 {
        self.fifo_ctl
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

    const fn next_data_format_for_range(&self, range: Range, full_res: bool) -> u8 {
        let preserved = self.data_format & (reg::FORMAT_SELF_TEST | reg::FORMAT_INT_INVERT);
        let full = if full_res { reg::FORMAT_FULL_RES } else { 0 };
        preserved | full | range.bits()
    }

    const fn next_data_format_for_self_test(&self, enable: bool) -> u8 {
        if enable {
            self.data_format | reg::FORMAT_SELF_TEST
        } else {
            self.data_format & !reg::FORMAT_SELF_TEST
        }
    }

    const fn next_data_format_for_int_invert(&self, active_low: bool) -> u8 {
        if active_low {
            self.data_format | reg::FORMAT_INT_INVERT
        } else {
            self.data_format & !reg::FORMAT_INT_INVERT
        }
    }

    const fn next_power_ctl_for_measure(&self, measure: bool) -> u8 {
        if measure {
            self.power_ctl | reg::POWER_MEASURE
        } else {
            self.power_ctl & !reg::POWER_MEASURE
        }
    }

    const fn next_power_ctl_for_sleep(&self, sleep: bool, wakeup: WakeupRate) -> u8 {
        let cleared = self.power_ctl & !(reg::POWER_SLEEP | reg::POWER_WAKEUP_MASK);
        let sleep_bit = if sleep { reg::POWER_SLEEP } else { 0 };
        cleared | sleep_bit | (wakeup as u8)
    }

    const fn next_power_ctl_for_auto_sleep(&self, enable: bool) -> u8 {
        if enable {
            self.power_ctl | reg::POWER_LINK | reg::POWER_AUTO_SLEEP
        } else {
            self.power_ctl & !reg::POWER_AUTO_SLEEP
        }
    }
}

impl<I: I2c> Adxl345<I> {
    /// Reads [`reg::DEVID`] (`0x00`).
    pub fn read_device_id(&mut self) -> Result<u8> {
        self.read_reg(reg::DEVID)
    }

    /// Reads [`reg::DEVID`] and verifies it equals [`DEVICE_ID`] (`0xE5`).
    ///
    /// Returns `Err(Status::NO_DEVICE)` on ID mismatch.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_device_id()?;
        if id != DEVICE_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Validates `config`, probes `DEVID` (`0xE5`), places the sensor in standby, writes
    /// `BW_RATE`, `DATA_FORMAT`, and `FIFO_CTL`, and enters measurement mode (`POWER_MEASURE`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `config` contains an
    /// invalid low-power ODR or FIFO watermark (`> 31`), and `Err(Status::NO_DEVICE)` on ID
    /// mismatch without writing any configuration register. Shadow registers are updated only
    /// after each corresponding bus write succeeds.
    pub fn init(&mut self, config: AccelConfig) -> Result<()> {
        let bw_rate = config.odr.encode_bw_rate(config.low_power)?;
        let fifo_ctl = config.fifo.encode()?;
        let data_format = config.encode_data_format();

        let _ = self.probe()?;
        self.write_reg(reg::POWER_CTL, 0x00)?;
        self.power_ctl = 0x00;

        self.write_reg(reg::BW_RATE, bw_rate)?;
        self.bw_rate = bw_rate;
        self.odr = config.odr;
        self.low_power = config.low_power;

        self.write_reg(reg::DATA_FORMAT, data_format)?;
        self.data_format = data_format;
        self.range = config.range;
        self.full_res = config.full_res;

        self.write_reg(reg::FIFO_CTL, fifo_ctl)?;
        self.fifo_ctl = fifo_ctl;

        self.write_reg(reg::POWER_CTL, reg::POWER_MEASURE)?;
        self.power_ctl = reg::POWER_MEASURE;
        Ok(())
    }

    /// Sets full-scale [`Range`] and `full_res` (`DATA_FORMAT.FULL_RES`), preserving `SELF_TEST`
    /// and `INT_INVERT`. Leaves shadow state unchanged on bus error.
    pub fn set_range(&mut self, range: Range, full_res: bool) -> Result<()> {
        let next = self.next_data_format_for_range(range, full_res);
        self.write_reg(reg::DATA_FORMAT, next)?;
        self.data_format = next;
        self.range = range;
        self.full_res = full_res;
        Ok(())
    }

    /// Enables or disables electrostatic self-test (`DATA_FORMAT.SELF_TEST`, bit 7).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_self_test(&mut self, enable: bool) -> Result<()> {
        let next = self.next_data_format_for_self_test(enable);
        self.write_reg(reg::DATA_FORMAT, next)?;
        self.data_format = next;
        Ok(())
    }

    /// Configures interrupt pin polarity (`DATA_FORMAT.INT_INVERT`: `true` = active low,
    /// `false` = active high). Leaves shadow state unchanged on bus error.
    pub fn set_int_invert(&mut self, active_low: bool) -> Result<()> {
        let next = self.next_data_format_for_int_invert(active_low);
        self.write_reg(reg::DATA_FORMAT, next)?;
        self.data_format = next;
        Ok(())
    }

    /// Configures output data rate and low-power mode (`BW_RATE`, `0x2C`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus when `low_power` is
    /// requested outside `12.5..=400 Hz`. Leaves shadow state unchanged on bus error.
    pub fn set_odr(&mut self, odr: OutputDataRate, low_power: bool) -> Result<()> {
        let next = odr.encode_bw_rate(low_power)?;
        self.write_reg(reg::BW_RATE, next)?;
        self.bw_rate = next;
        self.odr = odr;
        self.low_power = low_power;
        Ok(())
    }

    /// Writes a full [`PowerConfig`] to [`reg::POWER_CTL`] (`0x2D`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_power_config(&mut self, config: PowerConfig) -> Result<()> {
        let next = config.encode();
        self.write_reg(reg::POWER_CTL, next)?;
        self.power_ctl = next;
        Ok(())
    }

    /// Enables (`true`) or disables (`false`, standby) measurement mode (`POWER_CTL.Measure`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_measure(&mut self, measure: bool) -> Result<()> {
        let next = self.next_power_ctl_for_measure(measure);
        self.write_reg(reg::POWER_CTL, next)?;
        self.power_ctl = next;
        Ok(())
    }

    /// Places the sensor in standby mode (`POWER_CTL.Measure = 0`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_standby(&mut self) -> Result<()> {
        self.set_measure(false)
    }

    /// Configures sleep mode (`POWER_CTL.Sleep`) and sleep [`WakeupRate`].
    /// Leaves shadow state unchanged on bus error.
    pub fn set_sleep(&mut self, sleep: bool, wakeup: WakeupRate) -> Result<()> {
        let next = self.next_power_ctl_for_sleep(sleep, wakeup);
        self.write_reg(reg::POWER_CTL, next)?;
        self.power_ctl = next;
        Ok(())
    }

    /// Enables or disables auto-sleep (`POWER_CTL.AUTO_SLEEP`). Enabling auto-sleep also sets
    /// `POWER_CTL.Link` as required by the datasheet. Leaves shadow state unchanged on bus error.
    pub fn set_auto_sleep(&mut self, enable: bool) -> Result<()> {
        let next = self.next_power_ctl_for_auto_sleep(enable);
        self.write_reg(reg::POWER_CTL, next)?;
        self.power_ctl = next;
        Ok(())
    }

    /// Writes the signed 8-bit user offset trim registers `OFSX`, `OFSY`, `OFSZ` (`15.6 mg/LSB`).
    pub fn set_offsets(&mut self, x: i8, y: i8, z: i8) -> Result<()> {
        self.bus
            .write(self.address, &[reg::OFSX, x as u8, y as u8, z as u8])
            .map_err(i2c_status)
    }

    /// Reads the signed 8-bit user offset trim registers `OFSX`, `OFSY`, `OFSZ` (`15.6 mg/LSB`).
    pub fn read_offsets(&mut self) -> Result<[i8; 3]> {
        let mut buf = [0u8; 3];
        self.read_burst(reg::OFSX, &mut buf)?;
        Ok([buf[0] as i8, buf[1] as i8, buf[2] as i8])
    }

    /// Configures the 32-sample hardware FIFO (`FIFO_CTL`, `0x38`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `cfg.samples > 31`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_fifo_config(&mut self, cfg: FifoConfig) -> Result<()> {
        let next = cfg.encode()?;
        self.write_reg(reg::FIFO_CTL, next)?;
        self.fifo_ctl = next;
        Ok(())
    }

    /// Reads [`reg::FIFO_STATUS`] (`0x39`) and decodes the trigger flag and entry count.
    pub fn read_fifo_status(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(self.read_reg(reg::FIFO_STATUS)?))
    }

    /// Drains up to `out.len().min(32)` buffered samples from the hardware FIFO into `out`
    /// without allocating, returning the number of samples written.
    ///
    /// Per ADI ADXL345 Rev. G ("Retrieving Data from FIFO"), each sample is read as a coherent
    /// 6-byte multi-byte transfer starting at [`reg::DATAX0`] (`0x32`).
    pub fn read_fifo_burst(&mut self, out: &mut [AccelSample]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let status = self.read_fifo_status()?;
        let count = (status.entries as usize).min(FIFO_DEPTH).min(out.len());
        let mut idx = 0;
        while idx < count {
            out[idx] = self.read_accel_fixed()?;
            idx += 1;
        }
        Ok(count)
    }

    /// Configures single- and double-tap detection (`THRESH_TAP`, `DUR`, `LATENT`, `WINDOW`,
    /// `TAP_AXES`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `cfg.axes_mask` sets
    /// any reserved bit outside `bits 3..=0` ([`reg::TAP_AXES_MASK`]).
    pub fn configure_tap(&mut self, cfg: TapConfig) -> Result<()> {
        if (cfg.axes_mask & !reg::TAP_AXES_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::THRESH_TAP, cfg.threshold)?;
        self.bus
            .write(
                self.address,
                &[reg::DUR, cfg.duration, cfg.latent, cfg.window],
            )
            .map_err(i2c_status)?;
        self.write_reg(reg::TAP_AXES, cfg.axes_mask)
    }

    /// Configures activity and inactivity detection (`THRESH_ACT`, `THRESH_INACT`, `TIME_INACT`,
    /// `ACT_INACT_CTL`).
    pub fn configure_activity(&mut self, cfg: ActivityConfig) -> Result<()> {
        self.bus
            .write(
                self.address,
                &[
                    reg::THRESH_ACT,
                    cfg.act_threshold,
                    cfg.inact_threshold,
                    cfg.inact_time_s,
                    cfg.act_inact_ctl,
                ],
            )
            .map_err(i2c_status)
    }

    /// Configures free-fall detection (`THRESH_FF`, `TIME_FF`).
    pub fn configure_freefall(&mut self, cfg: FreefallConfig) -> Result<()> {
        self.bus
            .write(self.address, &[reg::THRESH_FF, cfg.threshold, cfg.time])
            .map_err(i2c_status)
    }

    /// Writes the interrupt enable mask (`INT_ENABLE`, `0x2E`).
    pub fn set_int_enable(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::INT_ENABLE, mask)
    }

    /// Writes the interrupt pin map (`INT_MAP`, `0x2F`: `0` = `INT1`, `1` = `INT2`).
    pub fn set_int_map(&mut self, int2_mask: u8) -> Result<()> {
        self.write_reg(reg::INT_MAP, int2_mask)
    }

    /// Reads and clears latched interrupt source flags (`INT_SOURCE`, `0x30`).
    pub fn read_int_source(&mut self) -> Result<IntFlags> {
        Ok(IntFlags(self.read_reg(reg::INT_SOURCE)?))
    }

    /// Reads activity, sleep, and tap source flags (`ACT_TAP_STATUS`, `0x2B`).
    pub fn read_act_tap_status(&mut self) -> Result<ActTapStatus> {
        Ok(ActTapStatus(self.read_reg(reg::ACT_TAP_STATUS)?))
    }

    /// Reads one coherent 6-byte `DATAX0..=DATAZ1` burst as raw signed 16-bit `[x, y, z]` counts.
    pub fn read_raw(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst(reg::DATAX0, &mut buf)?;
        Ok(decode_xyz(buf))
    }

    /// Reads one coherent 3-axis acceleration sample in signed milli-g (`mg`) using the cached
    /// [`Range`] and `full_res` mode.
    pub fn read_accel_fixed(&mut self) -> Result<AccelSample> {
        let raw = self.read_raw()?;
        Ok(raw_xyz_to_sample(raw, self.range, self.full_res))
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .map_err(i2c_status)
    }
}

impl<I: I2c> Accelerometer for Adxl345<I> {
    fn read_accel_fixed(&mut self) -> Result<AccelSample> {
        Adxl345::read_accel_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Adxl345<I> {
    /// Async twin of [`read_device_id`](Self::read_device_id).
    pub async fn read_device_id_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::DEVID).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.read_device_id_async().await?;
        if id != DEVICE_ID {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, config: AccelConfig) -> Result<()> {
        let bw_rate = config.odr.encode_bw_rate(config.low_power)?;
        let fifo_ctl = config.fifo.encode()?;
        let data_format = config.encode_data_format();

        let _ = self.probe_async().await?;
        self.write_reg_async(reg::POWER_CTL, 0x00).await?;
        self.power_ctl = 0x00;

        self.write_reg_async(reg::BW_RATE, bw_rate).await?;
        self.bw_rate = bw_rate;
        self.odr = config.odr;
        self.low_power = config.low_power;

        self.write_reg_async(reg::DATA_FORMAT, data_format).await?;
        self.data_format = data_format;
        self.range = config.range;
        self.full_res = config.full_res;

        self.write_reg_async(reg::FIFO_CTL, fifo_ctl).await?;
        self.fifo_ctl = fifo_ctl;

        self.write_reg_async(reg::POWER_CTL, reg::POWER_MEASURE)
            .await?;
        self.power_ctl = reg::POWER_MEASURE;
        Ok(())
    }

    /// Async twin of [`set_range`](Self::set_range).
    pub async fn set_range_async(&mut self, range: Range, full_res: bool) -> Result<()> {
        let next = self.next_data_format_for_range(range, full_res);
        self.write_reg_async(reg::DATA_FORMAT, next).await?;
        self.data_format = next;
        self.range = range;
        self.full_res = full_res;
        Ok(())
    }

    /// Async twin of [`set_self_test`](Self::set_self_test).
    pub async fn set_self_test_async(&mut self, enable: bool) -> Result<()> {
        let next = self.next_data_format_for_self_test(enable);
        self.write_reg_async(reg::DATA_FORMAT, next).await?;
        self.data_format = next;
        Ok(())
    }

    /// Async twin of [`set_int_invert`](Self::set_int_invert).
    pub async fn set_int_invert_async(&mut self, active_low: bool) -> Result<()> {
        let next = self.next_data_format_for_int_invert(active_low);
        self.write_reg_async(reg::DATA_FORMAT, next).await?;
        self.data_format = next;
        Ok(())
    }

    /// Async twin of [`set_odr`](Self::set_odr).
    pub async fn set_odr_async(&mut self, odr: OutputDataRate, low_power: bool) -> Result<()> {
        let next = odr.encode_bw_rate(low_power)?;
        self.write_reg_async(reg::BW_RATE, next).await?;
        self.bw_rate = next;
        self.odr = odr;
        self.low_power = low_power;
        Ok(())
    }

    /// Async twin of [`set_power_config`](Self::set_power_config).
    pub async fn set_power_config_async(&mut self, config: PowerConfig) -> Result<()> {
        let next = config.encode();
        self.write_reg_async(reg::POWER_CTL, next).await?;
        self.power_ctl = next;
        Ok(())
    }

    /// Async twin of [`set_measure`](Self::set_measure).
    pub async fn set_measure_async(&mut self, measure: bool) -> Result<()> {
        let next = self.next_power_ctl_for_measure(measure);
        self.write_reg_async(reg::POWER_CTL, next).await?;
        self.power_ctl = next;
        Ok(())
    }

    /// Async twin of [`set_standby`](Self::set_standby).
    pub async fn set_standby_async(&mut self) -> Result<()> {
        self.set_measure_async(false).await
    }

    /// Async twin of [`set_sleep`](Self::set_sleep).
    pub async fn set_sleep_async(&mut self, sleep: bool, wakeup: WakeupRate) -> Result<()> {
        let next = self.next_power_ctl_for_sleep(sleep, wakeup);
        self.write_reg_async(reg::POWER_CTL, next).await?;
        self.power_ctl = next;
        Ok(())
    }

    /// Async twin of [`set_auto_sleep`](Self::set_auto_sleep).
    pub async fn set_auto_sleep_async(&mut self, enable: bool) -> Result<()> {
        let next = self.next_power_ctl_for_auto_sleep(enable);
        self.write_reg_async(reg::POWER_CTL, next).await?;
        self.power_ctl = next;
        Ok(())
    }

    /// Async twin of [`set_offsets`](Self::set_offsets).
    pub async fn set_offsets_async(&mut self, x: i8, y: i8, z: i8) -> Result<()> {
        self.bus
            .write(self.address, &[reg::OFSX, x as u8, y as u8, z as u8])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_offsets`](Self::read_offsets).
    pub async fn read_offsets_async(&mut self) -> Result<[i8; 3]> {
        let mut buf = [0u8; 3];
        self.read_burst_async(reg::OFSX, &mut buf).await?;
        Ok([buf[0] as i8, buf[1] as i8, buf[2] as i8])
    }

    /// Async twin of [`set_fifo_config`](Self::set_fifo_config).
    pub async fn set_fifo_config_async(&mut self, cfg: FifoConfig) -> Result<()> {
        let next = cfg.encode()?;
        self.write_reg_async(reg::FIFO_CTL, next).await?;
        self.fifo_ctl = next;
        Ok(())
    }

    /// Async twin of [`read_fifo_status`](Self::read_fifo_status).
    pub async fn read_fifo_status_async(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(
            self.read_reg_async(reg::FIFO_STATUS).await?,
        ))
    }

    /// Async twin of [`read_fifo_burst`](Self::read_fifo_burst).
    pub async fn read_fifo_burst_async(&mut self, out: &mut [AccelSample]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let status = self.read_fifo_status_async().await?;
        let count = (status.entries as usize).min(FIFO_DEPTH).min(out.len());
        let mut idx = 0;
        while idx < count {
            out[idx] = self.read_accel_fixed_async().await?;
            idx += 1;
        }
        Ok(count)
    }

    /// Async twin of [`configure_tap`](Self::configure_tap).
    pub async fn configure_tap_async(&mut self, cfg: TapConfig) -> Result<()> {
        if (cfg.axes_mask & !reg::TAP_AXES_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::THRESH_TAP, cfg.threshold).await?;
        self.bus
            .write(
                self.address,
                &[reg::DUR, cfg.duration, cfg.latent, cfg.window],
            )
            .await
            .map_err(i2c_status)?;
        self.write_reg_async(reg::TAP_AXES, cfg.axes_mask).await
    }

    /// Async twin of [`configure_activity`](Self::configure_activity).
    pub async fn configure_activity_async(&mut self, cfg: ActivityConfig) -> Result<()> {
        self.bus
            .write(
                self.address,
                &[
                    reg::THRESH_ACT,
                    cfg.act_threshold,
                    cfg.inact_threshold,
                    cfg.inact_time_s,
                    cfg.act_inact_ctl,
                ],
            )
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`configure_freefall`](Self::configure_freefall).
    pub async fn configure_freefall_async(&mut self, cfg: FreefallConfig) -> Result<()> {
        self.bus
            .write(self.address, &[reg::THRESH_FF, cfg.threshold, cfg.time])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`set_int_enable`](Self::set_int_enable).
    pub async fn set_int_enable_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::INT_ENABLE, mask).await
    }

    /// Async twin of [`set_int_map`](Self::set_int_map).
    pub async fn set_int_map_async(&mut self, int2_mask: u8) -> Result<()> {
        self.write_reg_async(reg::INT_MAP, int2_mask).await
    }

    /// Async twin of [`read_int_source`](Self::read_int_source).
    pub async fn read_int_source_async(&mut self) -> Result<IntFlags> {
        Ok(IntFlags(self.read_reg_async(reg::INT_SOURCE).await?))
    }

    /// Async twin of [`read_act_tap_status`](Self::read_act_tap_status).
    pub async fn read_act_tap_status_async(&mut self) -> Result<ActTapStatus> {
        Ok(ActTapStatus(
            self.read_reg_async(reg::ACT_TAP_STATUS).await?,
        ))
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst_async(reg::DATAX0, &mut buf).await?;
        Ok(decode_xyz(buf))
    }

    /// Async twin of [`read_accel_fixed`](Self::read_accel_fixed).
    pub async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
        let raw = self.read_raw_async().await?;
        Ok(raw_xyz_to_sample(raw, self.range, self.full_res))
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.bus
            .write_read(self.address, &[register], &mut byte)
            .await
            .map_err(i2c_status)?;
        Ok(byte[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAccelerometer for Adxl345<I> {
    async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
        Adxl345::read_accel_fixed_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_validation_accepts_only_hardware_addresses() {
        assert!(is_valid_address(DEFAULT_ADDRESS));
        assert!(is_valid_address(ALT_ADDRESS));
        assert_eq!(DEFAULT_ADDRESS, 0x53);
        assert_eq!(ALT_ADDRESS, 0x1D);
        assert_eq!(DEVICE_ID, 0xE5);
        for bad in [0x00u8, 0x1C, 0x1E, 0x52, 0x54, 0x77, 0xFF] {
            assert!(!is_valid_address(bad));
        }
    }

    #[test]
    fn scaling_matches_datasheet_for_full_res_and_10bit_modes() {
        // Full-resolution mode: constant 4 mg/LSB nominal across all ranges.
        for range in [Range::G2, Range::G4, Range::G8, Range::G16] {
            assert_eq!(range.mg_per_lsb(true), 4);
            assert_eq!(raw_to_mg(0, range, true), 0);
            assert_eq!(raw_to_mg(250, range, true), 1_000);
            assert_eq!(raw_to_mg(-250, range, true), -1_000);
            assert_eq!(raw_to_mg(4_095, range, true), 16_380);
            assert_eq!(raw_to_mg(-4_096, range, true), -16_384);
        }

        // Fixed 10-bit mode: 4 / 8 / 16 / 32 mg/LSB for +-2g / +-4g / +-8g / +-16g.
        assert_eq!(Range::G2.mg_per_lsb(false), 4);
        assert_eq!(Range::G4.mg_per_lsb(false), 8);
        assert_eq!(Range::G8.mg_per_lsb(false), 16);
        assert_eq!(Range::G16.mg_per_lsb(false), 32);

        assert_eq!(raw_to_mg(250, Range::G2, false), 1_000);
        assert_eq!(raw_to_mg(125, Range::G4, false), 1_000);
        assert_eq!(raw_to_mg(-63, Range::G8, false), -1_008);
        assert_eq!(raw_to_mg(32, Range::G16, false), 1_024);

        // Extreme i16 values never overflow i32.
        assert_eq!(raw_to_mg(i16::MAX, Range::G16, false), 1_048_544);
        assert_eq!(raw_to_mg(i16::MIN, Range::G16, false), -1_048_576);
    }

    #[test]
    fn decodes_le_burst_and_builds_sample() {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&250i16.to_le_bytes());
        buf[2..4].copy_from_slice(&(-125i16).to_le_bytes());
        buf[4..6].copy_from_slice(&512i16.to_le_bytes());
        let raw = decode_xyz(buf);
        assert_eq!(raw, [250, -125, 512]);
        assert_eq!(
            raw_xyz_to_sample(raw, Range::G16, true),
            AccelSample::from_mg([1_000, -500, 2_048])
        );
        assert_eq!(
            raw_xyz_to_sample(raw, Range::G8, false),
            AccelSample::from_mg([4_000, -2_000, 8_192])
        );
    }

    #[test]
    fn odr_encodings_and_low_power_bounds_match_table_7_and_8() {
        let all = [
            (OutputDataRate::Hz0_10, 0x00u8, false),
            (OutputDataRate::Hz0_20, 0x01, false),
            (OutputDataRate::Hz0_39, 0x02, false),
            (OutputDataRate::Hz0_78, 0x03, false),
            (OutputDataRate::Hz1_56, 0x04, false),
            (OutputDataRate::Hz3_13, 0x05, false),
            (OutputDataRate::Hz6_25, 0x06, false),
            (OutputDataRate::Hz12_5, 0x07, true),
            (OutputDataRate::Hz25, 0x08, true),
            (OutputDataRate::Hz50, 0x09, true),
            (OutputDataRate::Hz100, 0x0A, true),
            (OutputDataRate::Hz200, 0x0B, true),
            (OutputDataRate::Hz400, 0x0C, true),
            (OutputDataRate::Hz800, 0x0D, false),
            (OutputDataRate::Hz1600, 0x0E, false),
            (OutputDataRate::Hz3200, 0x0F, false),
        ];
        for (odr, code, lp_ok) in all {
            assert_eq!(odr.supports_low_power(), lp_ok);
            assert_eq!(odr.encode_bw_rate(false), Ok(code));
            if lp_ok {
                assert_eq!(odr.encode_bw_rate(true), Ok(reg::BW_LOW_POWER | code));
            } else {
                assert_eq!(odr.encode_bw_rate(true), Err(Status::INVALID_ARGUMENT));
            }
        }
    }

    #[test]
    fn register_encodings_and_status_decoders_match_rev_g() {
        assert_eq!(AccelConfig::default().encode_data_format(), 0x08);
        let cfg = AccelConfig {
            range: Range::G16,
            full_res: true,
            odr: OutputDataRate::Hz400,
            low_power: true,
            int_invert: true,
            fifo: FifoConfig {
                mode: FifoMode::Trigger,
                trigger_int2: true,
                samples: 31,
            },
        };
        assert_eq!(cfg.encode_data_format(), 0x2B);
        assert_eq!(cfg.fifo.encode(), Ok(0xFF));
        assert_eq!(
            FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                samples: 32,
            }
            .encode(),
            Err(Status::INVALID_ARGUMENT)
        );

        let pwr = PowerConfig {
            link: true,
            auto_sleep: true,
            measure: true,
            sleep: true,
            wakeup: WakeupRate::Hz1,
        };
        assert_eq!(pwr.encode(), 0x3F);

        let fs = FifoStatus::from_raw(reg::FIFO_TRIG | 24);
        assert!(fs.triggered);
        assert_eq!(fs.entries, 24);
        let fs_empty = FifoStatus::from_raw(0x00);
        assert!(!fs_empty.triggered);
        assert_eq!(fs_empty.entries, 0);

        let ints = IntFlags(0xFF);
        assert_eq!(ints.raw(), 0xFF);
        assert!(ints.data_ready());
        assert!(ints.single_tap());
        assert!(ints.double_tap());
        assert!(ints.activity());
        assert!(ints.inactivity());
        assert!(ints.free_fall());
        assert!(ints.watermark());
        assert!(ints.overrun());
        assert!(!IntFlags(0x00).data_ready());

        let st = ActTapStatus(0x7F);
        assert_eq!(st.raw(), 0x7F);
        assert!(st.act_x());
        assert!(st.act_y());
        assert!(st.act_z());
        assert!(st.asleep());
        assert!(st.tap_x());
        assert!(st.tap_y());
        assert!(st.tap_z());
        assert!(!ActTapStatus(0x00).asleep());
    }
}
