//! Generic, board-agnostic STMicroelectronics LPS22HB MEMS nano barometric pressure
//! (`260..=1260 hPa`) and internal temperature sensor driver over I2C (`0x5C` with `SDO/SA0` low,
//! `0x5D` with `SDO/SA0` high).
//!
//! Status: `untested on board`.
//!
//! Register map (`0x0B..=0x0D`, `0x0F..=0x12`, `0x14..=0x1A`, `0x25..=0x2C`, `0x33`), fixed device
//! ID (`0xB1`), 7-bit I2C addresses (`0x5C` / `0x5D`), output data rates (`OneShot`, `1`, `10`,
//! `25`, `50`, `75 Hz`), configurable low-pass filter (`ODR/9`, `ODR/20`), Block Data Update
//! (`BDU`), low-current mode (`RES_CONF.LC_EN`), differential pressure interrupts (`INTERRUPT_CFG`,
//! `THS_P`, `INT_SOURCE`, `CTRL_REG3`), pressure offset (`RPDS`), reference pressure (`REF_P`),
//! and 32-level hardware FIFO (`Bypass`, `Fifo`, `Stream`, `StreamToFifo`, `BypassToStream`,
//! `DynamicStream`, `BypassToFifo`) follow the STMicroelectronics LPS22HB Datasheet (DS11122).
//!
//! Multi-byte register accesses rely on `CTRL_REG2.IF_ADD_INC` (`0x10`, enabled by default at
//! reset and kept set by every write to `CTRL_REG2`), so coherent burst reads start directly at
//! [`reg::PRESS_OUT_XL`] (`0x28`, 5 bytes for pressure + temperature or 3 bytes for pressure) and
//! [`reg::TEMP_OUT_L`] (`0x2B`, 2 bytes) without setting bit 7 (`0x80`).
//!
//! Raw 24-bit signed pressure counts (`4096 LSB/hPa` = `40.96 LSB/Pa`) are scaled to whole
//! pascals (`Pa`) using exact pure-32-bit integer multiplication and right shift
//! (`((raw * 25) + 512) >> 10`, since `100 / 4096 = 25 / 1024`), with zero floating-point
//! operations, zero division or remainder instructions, and zero steady-state allocations. Raw
//! 16-bit signed temperature counts (`100 LSB/°C`) directly represent hundredths of a degree
//! Celsius (`°C * 100`) and multiply by `10` for exact millicelsius (`mC`).
//!
//! Implements [`Barometer`] and [`TempSensor`], plus `AsyncBarometer` and `AsyncTempSensor` when
//! the `async` feature is enabled.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_barometer::AsyncBarometer;
pub use lemnos_contract_barometer::{BaroSample, Barometer};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address with `SDO/SA0` tied low (`1011100b`).
pub const DEFAULT_ADDRESS: u8 = 0x5C;
/// Alternate 7-bit I2C address with `SDO/SA0` tied high (`1011101b`).
pub const ALT_ADDRESS: u8 = 0x5D;
/// Fixed device identifier read from [`reg::WHO_AM_I`] (`0x0F`).
pub const WHO_AM_I: u8 = 0xB1;
/// Maximum number of pressure + temperature samples held by the hardware FIFO.
pub const FIFO_DEPTH: usize = 32;

/// Minimum signed 24-bit pressure count (`-2^23`).
const MIN_I24: i32 = -0x0080_0000;
/// Maximum signed 24-bit pressure count (`2^23 - 1`).
const MAX_I24: i32 = 0x007F_FFFF;

/// Returns `true` when `address` is one of the two LPS22HB 7-bit I2C addresses (`0x5C` or `0x5D`).
pub const fn is_valid_address(address: u8) -> bool {
    address == DEFAULT_ADDRESS || address == ALT_ADDRESS
}

/// STMicroelectronics LPS22HB register addresses and bit masks (DS11122 Table 17 & Section 9).
pub mod reg {
    /// Interrupt mode configuration (`AUTORIFP..=PHE`; reset `0x00`).
    pub const INTERRUPT_CFG: u8 = 0x0B;
    /// Pressure interrupt threshold low byte (`THS[7:0]`; reset `0x00`).
    pub const THS_P_L: u8 = 0x0C;
    /// Pressure interrupt threshold high byte (`0`, `THS[14:8]`; reset `0x00`).
    pub const THS_P_H: u8 = 0x0D;
    /// Device identification register (read-only, fixed [`crate::WHO_AM_I`] = `0xB1`).
    pub const WHO_AM_I: u8 = 0x0F;
    /// Control register 1 (`ODR[6:4]`, `EN_LPFP[3]`, `LPFP_CFG[2]`, `BDU[1]`, `SIM[0]`;
    /// reset `0x00`).
    pub const CTRL_REG1: u8 = 0x10;
    /// Control register 2 (`BOOT[7]`, `FIFO_EN[6]`, `STOP_ON_FTH[5]`, `IF_ADD_INC[4]`,
    /// `I2C_DIS[3]`, `SWRESET[2]`, `ONE_SHOT[0]`; reset `0x10`).
    pub const CTRL_REG2: u8 = 0x11;
    /// Control register 3 (`INT_DRDY` pin routing and electrical mode; reset `0x00`).
    pub const CTRL_REG3: u8 = 0x12;
    /// Hardware FIFO control (`F_MODE[7:5]`, `WTM[4:0]`; reset `0x00`).
    pub const FIFO_CTRL: u8 = 0x14;
    /// Reference pressure output/input lowest byte (`REFL[7:0]`; reset `0x00`).
    pub const REF_P_XL: u8 = 0x15;
    /// Reference pressure output/input middle byte (`REFL[15:8]`; reset `0x00`).
    pub const REF_P_L: u8 = 0x16;
    /// Reference pressure output/input highest byte (`REFL[23:16]`; reset `0x00`).
    pub const REF_P_H: u8 = 0x17;
    /// Pressure offset low byte (`RPDS[7:0]`; reset `0x00`).
    pub const RPDS_L: u8 = 0x18;
    /// Pressure offset high byte (`RPDS[15:8]`; reset `0x00`).
    pub const RPDS_H: u8 = 0x19;
    /// Low-power mode resolution configuration (`LC_EN[0]`; reset `0x00`).
    pub const RES_CONF: u8 = 0x1A;
    /// Interrupt source register (`BOOT_STATUS[7]`, `IA[2]`, `PL[1]`, `PH[0]`, read-only;
    /// reading clears latched interrupt).
    pub const INT_SOURCE: u8 = 0x25;
    /// Hardware FIFO status (`FTH_FIFO[7]`, `OVR[6]`, `FSS[5:0]`, read-only).
    pub const FIFO_STATUS: u8 = 0x26;
    /// Data status register (`T_OR[5]`, `P_OR[4]`, `T_DA[1]`, `P_DA[0]`, read-only).
    pub const STATUS: u8 = 0x27;
    /// Pressure output lowest byte (`POUT[7:0]`, 24-bit signed two's complement LE, read-only).
    pub const PRESS_OUT_XL: u8 = 0x28;
    /// Pressure output middle byte (`POUT[15:8]`, read-only).
    pub const PRESS_OUT_L: u8 = 0x29;
    /// Pressure output highest byte (`POUT[23:16]`, read-only).
    pub const PRESS_OUT_H: u8 = 0x2A;
    /// Temperature output low byte (`TOUT[7:0]`, 16-bit signed two's complement LE, read-only).
    pub const TEMP_OUT_L: u8 = 0x2B;
    /// Temperature output high byte (`TOUT[15:8]`, read-only).
    pub const TEMP_OUT_H: u8 = 0x2C;
    /// Low-pass filter reset register (read-only; reading resets the LPF internal state).
    pub const LPFP_RES: u8 = 0x33;

    // `INTERRUPT_CFG` (0x0B) bit masks.
    /// Enable AutoRifP function (`AUTORIFP`, bit 7).
    pub const INT_CFG_AUTORIFP: u8 = 1 << 7;
    /// Reset AutoRifP function (`RESET_ARP`, bit 6).
    pub const INT_CFG_RESET_ARP: u8 = 1 << 6;
    /// Enable Autozero function (`AUTOZERO`, bit 5).
    pub const INT_CFG_AUTOZERO: u8 = 1 << 5;
    /// Reset Autozero function (`RESET_AZ`, bit 4).
    pub const INT_CFG_RESET_AZ: u8 = 1 << 4;
    /// Enable interrupt generation (`DIFF_EN`, bit 3).
    pub const INT_CFG_DIFF_EN: u8 = 1 << 3;
    /// Latch interrupt request to `INT_SOURCE` until read (`LIR`, bit 2).
    pub const INT_CFG_LIR: u8 = 1 << 2;
    /// Enable interrupt on differential pressure low event (`PLE`, bit 1).
    pub const INT_CFG_PLE: u8 = 1 << 1;
    /// Enable interrupt on differential pressure high event (`PHE`, bit 0).
    pub const INT_CFG_PHE: u8 = 1 << 0;

    // `THS_P_L` / `THS_P_H` (0x0C..=0x0D) limits.
    /// Maximum 15-bit unsigned pressure threshold (`0..=32767`, `16 LSB/hPa`; bit 15 must be `0`).
    pub const THS_P_MAX: u16 = 0x7FFF;

    // `CTRL_REG1` (0x10) bit masks.
    /// Output data rate field mask (`ODR[6:4]`).
    pub const CTRL1_ODR_MASK: u8 = 0x70;
    /// Low-pass filter field mask (`EN_LPFP[3] | LPFP_CFG[2]`).
    pub const CTRL1_LPFP_MASK: u8 = 0x0C;
    /// Enable low-pass filter on pressure data (`EN_LPFP`, bit 3).
    pub const CTRL1_EN_LPFP: u8 = 1 << 3;
    /// Low-pass filter bandwidth selection (`LPFP_CFG`, bit 2: `0` = `ODR/9`, `1` = `ODR/20`).
    pub const CTRL1_LPFP_CFG: u8 = 1 << 2;
    /// Block Data Update (`BDU`, bit 1): hold output registers until MSB and LSB are read.
    pub const CTRL1_BDU: u8 = 1 << 1;
    /// SPI Serial Interface Mode selection (`SIM`, bit 0; unused over I2C).
    pub const CTRL1_SIM: u8 = 1 << 0;

    // `CTRL_REG2` (0x11) bit masks.
    /// Reboot memory content (`BOOT`, bit 7, self-clearing).
    pub const CTRL2_BOOT: u8 = 1 << 7;
    /// Hardware FIFO enable (`FIFO_EN`, bit 6).
    pub const CTRL2_FIFO_EN: u8 = 1 << 6;
    /// Stop on FIFO watermark (`STOP_ON_FTH`, bit 5).
    pub const CTRL2_STOP_ON_FTH: u8 = 1 << 5;
    /// Auto-increment register address on multi-byte transfers (`IF_ADD_INC`, bit 4; reset `1`).
    pub const CTRL2_IF_ADD_INC: u8 = 1 << 4;
    /// Disable I2C interface (`I2C_DIS`, bit 3; never set by this I2C driver).
    pub const CTRL2_I2C_DIS: u8 = 1 << 3;
    /// Software reset (`SWRESET`, bit 2, self-clearing).
    pub const CTRL2_SWRESET: u8 = 1 << 2;
    /// Trigger one-shot pressure and temperature conversion (`ONE_SHOT`, bit 0, self-clearing).
    pub const CTRL2_ONE_SHOT: u8 = 1 << 0;

    // `CTRL_REG3` (0x12) bit masks (`INT_DRDY` pin control).
    /// Interrupt active level (`INT_H_L`, bit 7: `0` = active-high, `1` = active-low).
    pub const CTRL3_INT_H_L: u8 = 1 << 7;
    /// Interrupt pad driver mode (`PP_OD`, bit 6: `0` = push-pull, `1` = open-drain).
    pub const CTRL3_PP_OD: u8 = 1 << 6;
    /// Route FIFO full flag (`FSS5`) to `INT_DRDY` pin (`F_FSS5`, bit 5).
    pub const CTRL3_F_FSS5: u8 = 1 << 5;
    /// Route FIFO watermark status to `INT_DRDY` pin (`F_FTH`, bit 4).
    pub const CTRL3_F_FTH: u8 = 1 << 4;
    /// Route FIFO overrun flag to `INT_DRDY` pin (`F_OVR`, bit 3).
    pub const CTRL3_F_OVR: u8 = 1 << 3;
    /// Route data-ready signal to `INT_DRDY` pin (`DRDY`, bit 2).
    pub const CTRL3_DRDY: u8 = 1 << 2;
    /// `INT_S[1:0]` signal routing field mask (bits `1..=0`).
    pub const CTRL3_INT_S_MASK: u8 = 0x03;
    /// `INT_S = 00`: Data signal (`DRDY`, `F_FTH`, `F_OVR`, or `F_FSS5`).
    pub const CTRL3_INT_S_DATA: u8 = 0x00;
    /// `INT_S = 01`: Pressure high (`P_high`).
    pub const CTRL3_INT_S_P_HIGH: u8 = 0x01;
    /// `INT_S = 10`: Pressure low (`P_low`).
    pub const CTRL3_INT_S_P_LOW: u8 = 0x02;
    /// `INT_S = 11`: Pressure low OR high (`P_low OR P_high`).
    pub const CTRL3_INT_S_P_LOW_OR_HIGH: u8 = 0x03;

    // `FIFO_CTRL` (0x14) bit masks.
    /// FIFO operating mode field mask (`F_MODE[7:5]`).
    pub const FIFO_CTRL_MODE_MASK: u8 = 0xE0;
    /// FIFO watermark level mask (`WTM[4:0]`, `0..=31`).
    pub const FIFO_CTRL_WTM_MASK: u8 = 0x1F;

    // `RES_CONF` (0x1A) bit masks.
    /// Low-current mode enable (`LC_EN`, bit 0: `0` = normal, `1` = low-current).
    pub const RES_CONF_LC_EN: u8 = 1 << 0;

    // `INT_SOURCE` (0x25) bit masks.
    /// Reboot phase running (`BOOT_STATUS`, bit 7).
    pub const INT_SRC_BOOT_STATUS: u8 = 1 << 7;
    /// Interrupt active (`IA`, bit 2).
    pub const INT_SRC_IA: u8 = 1 << 2;
    /// Differential pressure low event occurred (`PL`, bit 1).
    pub const INT_SRC_PL: u8 = 1 << 1;
    /// Differential pressure high event occurred (`PH`, bit 0).
    pub const INT_SRC_PH: u8 = 1 << 0;

    // `FIFO_STATUS` (0x26) bit masks.
    /// FIFO level meets or exceeds watermark (`FTH_FIFO`, bit 7).
    pub const FIFO_STATUS_FTH: u8 = 1 << 7;
    /// FIFO overrun: at least one sample overwritten (`OVR`, bit 6).
    pub const FIFO_STATUS_OVR: u8 = 1 << 6;
    /// Number of unread samples stored in FIFO (`FSS[5:0]`, `0..=32`).
    pub const FIFO_STATUS_FSS_MASK: u8 = 0x3F;

    // `STATUS` (0x27) bit masks.
    /// Temperature data overrun (`T_OR`, bit 5).
    pub const STATUS_T_OR: u8 = 1 << 5;
    /// Pressure data overrun (`P_OR`, bit 4).
    pub const STATUS_P_OR: u8 = 1 << 4;
    /// New temperature data available (`T_DA`, bit 1).
    pub const STATUS_T_DA: u8 = 1 << 1;
    /// New pressure data available (`P_DA`, bit 0).
    pub const STATUS_P_DA: u8 = 1 << 0;
}

/// Output data rate selection (`CTRL_REG1[6:4]`, DS11122 Table 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OutputDataRate {
    /// Power-down / one-shot mode (`0b000`, hardware reset default).
    OneShot = 0x00,
    /// `1 Hz` continuous conversion (`0b001`).
    Hz1 = 0x10,
    /// `10 Hz` continuous conversion (`0b010`).
    Hz10 = 0x20,
    /// `25 Hz` continuous conversion (`0b011`, [`Config`] default).
    #[default]
    Hz25 = 0x30,
    /// `50 Hz` continuous conversion (`0b100`).
    Hz50 = 0x40,
    /// `75 Hz` continuous conversion (`0b101`).
    Hz75 = 0x50,
}

impl OutputDataRate {
    /// Encodes the `CTRL_REG1[6:4]` field (`0x00..=0x50`).
    pub const fn bits(self) -> u8 {
        self as u8
    }
}

/// Low-pass filter configuration on pressure data (`CTRL_REG1[3:2]`, DS11122 Table 19).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum LowPassFilter {
    /// Low-pass filter disabled; bandwidth is `ODR / 2` (`EN_LPFP = 0`, reset default).
    #[default]
    Disabled = 0x00,
    /// Low-pass filter enabled with cutoff `ODR / 9` (`EN_LPFP = 1`, `LPFP_CFG = 0`).
    OdrDiv9 = 0x08,
    /// Low-pass filter enabled with cutoff `ODR / 20` (`EN_LPFP = 1`, `LPFP_CFG = 1`).
    OdrDiv20 = 0x0C,
}

impl LowPassFilter {
    /// Encodes the `CTRL_REG1[3:2]` field (`0x00`, `0x08`, or `0x0C`).
    pub const fn bits(self) -> u8 {
        self as u8
    }
}

/// Hardware FIFO operating mode (`FIFO_CTRL[7:5]`, DS11122 Table 20).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FifoMode {
    /// FIFO bypassed (`0b000`, hardware reset default).
    #[default]
    Bypass = 0x00,
    /// Collects up to 32 values, then stops until reset (`0b001`).
    Fifo = 0x20,
    /// Continuous stream, overwriting oldest samples when full (`0b010`).
    Stream = 0x40,
    /// Streams until interrupt event, then switches to FIFO mode (`0b011`).
    StreamToFifo = 0x60,
    /// Bypass until interrupt event, then switches to Stream mode (`0b100`).
    BypassToStream = 0x80,
    /// Dynamic stream mode: keeps FIFO synced after read (`0b110`).
    DynamicStream = 0xC0,
    /// Bypass until interrupt event, then switches to FIFO mode (`0b111`).
    BypassToFifo = 0xE0,
}

impl FifoMode {
    /// Encodes the `FIFO_CTRL[7:5]` field.
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Returns `true` when `CTRL_REG2.FIFO_EN` must be enabled (`mode != FifoMode::Bypass`).
    pub const fn enables_fifo(self) -> bool {
        !matches!(self, Self::Bypass)
    }
}

/// Hardware FIFO configuration (`FIFO_CTRL`, `CTRL_REG2.FIFO_EN`, and `CTRL_REG2.STOP_ON_FTH`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FifoConfig {
    /// FIFO operating mode (`FIFO_CTRL[7:5]`).
    pub mode: FifoMode,
    /// FIFO watermark threshold (`FIFO_CTRL[4:0]`, `0..=31`).
    pub watermark: u8,
    /// Stop storing samples when FIFO reaches `watermark` (`CTRL_REG2.STOP_ON_FTH`).
    /// Ignored (cleared in `CTRL_REG2`) when `mode` is [`FifoMode::Bypass`].
    pub stop_on_watermark: bool,
}

impl FifoConfig {
    /// Creates the default FIFO configuration: [`FifoMode::Bypass`], watermark `0`,
    /// `stop_on_watermark = false`.
    pub const fn new() -> Self {
        Self {
            mode: FifoMode::Bypass,
            watermark: 0,
            stop_on_watermark: false,
        }
    }

    /// Encodes [`reg::FIFO_CTRL`] (`F_MODE[7:5] | WTM[4:0]`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `watermark > 31`.
    pub const fn encode_fifo_ctrl(self) -> Result<u8> {
        if self.watermark > reg::FIFO_CTRL_WTM_MASK {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(self.mode.bits() | self.watermark)
    }
}

impl Default for FifoConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Decoded hardware FIFO status (`FIFO_STATUS`, `0x26`, DS11122 Section 9.16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FifoStatus {
    /// `true` when FIFO fill level is equal to or higher than watermark (`FTH_FIFO`, bit 7).
    pub fth_reached: bool,
    /// `true` when FIFO is full and at least one sample has been overwritten (`OVR`, bit 6).
    pub overrun: bool,
    /// Number of unread pressure + temperature samples currently stored (`0..=32`, `FSS[5:0]`).
    pub entries: u8,
}

impl FifoStatus {
    /// Decodes a raw [`reg::FIFO_STATUS`] byte.
    pub const fn from_raw(raw: u8) -> Self {
        let fss = raw & reg::FIFO_STATUS_FSS_MASK;
        let entries = if fss > FIFO_DEPTH as u8 {
            FIFO_DEPTH as u8
        } else {
            fss
        };
        Self {
            fth_reached: (raw & reg::FIFO_STATUS_FTH) != 0,
            overrun: (raw & reg::FIFO_STATUS_OVR) != 0,
            entries,
        }
    }

    /// Returns `true` when zero unread samples are buffered in the FIFO.
    pub const fn is_empty(self) -> bool {
        self.entries == 0
    }
}

/// Data availability and overrun flags read from [`reg::STATUS`] (`0x27`, DS11122 Section 9.17).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StatusFlags(pub u8);

impl StatusFlags {
    /// Returns the raw [`reg::STATUS`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 5: temperature data overrun (`T_OR`).
    pub const fn temp_overrun(self) -> bool {
        (self.0 & reg::STATUS_T_OR) != 0
    }

    /// Bit 4: pressure data overrun (`P_OR`).
    pub const fn pressure_overrun(self) -> bool {
        (self.0 & reg::STATUS_P_OR) != 0
    }

    /// Bit 1: new temperature data available (`T_DA`).
    pub const fn temp_data_ready(self) -> bool {
        (self.0 & reg::STATUS_T_DA) != 0
    }

    /// Bit 0: new pressure data available (`P_DA`).
    pub const fn pressure_data_ready(self) -> bool {
        (self.0 & reg::STATUS_P_DA) != 0
    }

    /// Returns `true` when both pressure and temperature data are ready (`P_DA` and `T_DA`).
    pub const fn both_data_ready(self) -> bool {
        (self.0 & (reg::STATUS_P_DA | reg::STATUS_T_DA)) == (reg::STATUS_P_DA | reg::STATUS_T_DA)
    }
}

/// Interrupt source flags read from [`reg::INT_SOURCE`] (`0x25`, DS11122 Section 9.15).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IntSource(pub u8);

impl IntSource {
    /// Returns the raw [`reg::INT_SOURCE`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 7: internal boot/reboot phase is running (`BOOT_STATUS`).
    pub const fn boot_running(self) -> bool {
        (self.0 & reg::INT_SRC_BOOT_STATUS) != 0
    }

    /// Bit 2: one or more interrupt events have been generated (`IA`).
    pub const fn active(self) -> bool {
        (self.0 & reg::INT_SRC_IA) != 0
    }

    /// Bit 1: differential pressure low event occurred (`PL`).
    pub const fn pressure_low(self) -> bool {
        (self.0 & reg::INT_SRC_PL) != 0
    }

    /// Bit 0: differential pressure high event occurred (`PH`).
    pub const fn pressure_high(self) -> bool {
        (self.0 & reg::INT_SRC_PH) != 0
    }
}

/// Interrupt mode configuration written to [`reg::INTERRUPT_CFG`] (`0x0B`, DS11122 Section 9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterruptConfig {
    /// Enable AutoRifP function (`AUTORIFP`, bit 7).
    pub autorifp: bool,
    /// Reset AutoRifP function (`RESET_ARP`, bit 6).
    pub reset_arp: bool,
    /// Enable Autozero function (`AUTOZERO`, bit 5).
    pub autozero: bool,
    /// Reset Autozero function (`RESET_AZ`, bit 4).
    pub reset_az: bool,
    /// Enable differential pressure interrupt generation (`DIFF_EN`, bit 3).
    pub diff_en: bool,
    /// Latch interrupt request in `INT_SOURCE` until read (`LIR`, bit 2).
    pub latched: bool,
    /// Enable interrupt on differential pressure low event (`PLE`, bit 1).
    pub low_event: bool,
    /// Enable interrupt on differential pressure high event (`PHE`, bit 0).
    pub high_event: bool,
}

impl InterruptConfig {
    /// Creates an all-disabled [`InterruptConfig`] (`0x00`).
    pub const fn new() -> Self {
        Self {
            autorifp: false,
            reset_arp: false,
            autozero: false,
            reset_az: false,
            diff_en: false,
            latched: false,
            low_event: false,
            high_event: false,
        }
    }

    /// Encodes [`reg::INTERRUPT_CFG`] (`0x0B`).
    pub const fn encode(self) -> u8 {
        let mut out = 0u8;
        if self.autorifp {
            out |= reg::INT_CFG_AUTORIFP;
        }
        if self.reset_arp {
            out |= reg::INT_CFG_RESET_ARP;
        }
        if self.autozero {
            out |= reg::INT_CFG_AUTOZERO;
        }
        if self.reset_az {
            out |= reg::INT_CFG_RESET_AZ;
        }
        if self.diff_en {
            out |= reg::INT_CFG_DIFF_EN;
        }
        if self.latched {
            out |= reg::INT_CFG_LIR;
        }
        if self.low_event {
            out |= reg::INT_CFG_PLE;
        }
        if self.high_event {
            out |= reg::INT_CFG_PHE;
        }
        out
    }
}

impl Default for InterruptConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Configuration passed to [`Lps22hb::init`].
///
/// [`Default`] selects [`OutputDataRate::Hz25`], [`LowPassFilter::Disabled`], `bdu = true` (for
/// coherent multi-byte pressure and temperature reads), `low_current = false`, and
/// [`FifoMode::Bypass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Config {
    /// Output data rate (`CTRL_REG1[6:4]`).
    pub odr: OutputDataRate,
    /// Low-pass filter bandwidth (`CTRL_REG1[3:2]`).
    pub lpf: LowPassFilter,
    /// Block Data Update (`CTRL_REG1.BDU`, bit 1).
    pub bdu: bool,
    /// Low-current mode (`RES_CONF.LC_EN`, bit 0).
    pub low_current: bool,
    /// Hardware FIFO configuration (`FIFO_CTRL` and `CTRL_REG2`).
    pub fifo: FifoConfig,
}

impl Config {
    /// Creates the default configuration: `25 Hz`, LPF disabled, `BDU = true`, normal current
    /// mode, and FIFO bypass.
    pub const fn new() -> Self {
        Self {
            odr: OutputDataRate::Hz25,
            lpf: LowPassFilter::Disabled,
            bdu: true,
            low_current: false,
            fifo: FifoConfig::new(),
        }
    }

    /// Encodes [`reg::CTRL_REG1`] (`ODR[6:4] | LPFP[3:2] | BDU[1]`, `SIM = 0`).
    pub const fn encode_ctrl1(self) -> u8 {
        let bdu = if self.bdu { reg::CTRL1_BDU } else { 0 };
        self.odr.bits() | self.lpf.bits() | bdu
    }

    /// Encodes [`reg::CTRL_REG2`] (`FIFO_EN | STOP_ON_FTH | IF_ADD_INC`), always keeping
    /// `IF_ADD_INC` set and `I2C_DIS` cleared.
    pub const fn encode_ctrl2(self) -> u8 {
        let fifo_en = if self.fifo.mode.enables_fifo() {
            reg::CTRL2_FIFO_EN
        } else {
            0
        };
        let stop_on_fth = if self.fifo.mode.enables_fifo() && self.fifo.stop_on_watermark {
            reg::CTRL2_STOP_ON_FTH
        } else {
            0
        };
        reg::CTRL2_IF_ADD_INC | fifo_en | stop_on_fth
    }

    /// Encodes [`reg::RES_CONF`] (`LC_EN[0]`).
    pub const fn encode_res_conf(self) -> u8 {
        if self.low_current {
            reg::RES_CONF_LC_EN
        } else {
            0x00
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// One coherent LPS22HB barometric pressure and temperature reading in integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Measurement {
    /// Compensated atmospheric pressure in pascals (`Pa`, e.g. `101_325` = `1013.25 hPa`).
    pub pressure_pa: u32,
    /// Temperature in hundredths of a degree Celsius (`2525` = `+25.25 °C`).
    pub temp_c_x100: i16,
    /// Temperature in millicelsius (`25_250` = `+25.250 °C`).
    pub temp_mc: i32,
}

impl Measurement {
    /// Converts this reading into a [`BaroSample`].
    pub const fn to_baro_sample(self) -> BaroSample {
        BaroSample {
            pressure_pa: self.pressure_pa,
            temp_c_x100: self.temp_c_x100,
        }
    }
}

/// Decodes a 3-byte little-endian `PRESS_OUT_XL..=PRESS_OUT_H` burst into a sign-extended 24-bit
/// pressure count (`4096 LSB/hPa`, range `-8_388_608..=8_388_607`).
pub const fn decode_raw_pressure(buf: [u8; 3]) -> i32 {
    i32::from_le_bytes([0, buf[0], buf[1], buf[2]]) >> 8
}

/// Converts a raw signed 24-bit pressure count (`4096 LSB/hPa` = `40.96 LSB/Pa`) to whole pascals
/// (`Pa`) using exact pure-32-bit multiplication and right shift with nearest-integer rounding.
///
/// Since `100 / 4096 = 25 / 1024`, `((raw * 25) + 512) >> 10` performs zero floating-point
/// operations and zero integer divisions. Non-positive counts clamp to `0`, and inputs above
/// `0x007F_FFFF` (24-bit signed maximum) clamp to `0x007F_FFFF` (`204_800 Pa`) so intermediate
/// arithmetic can never overflow `u32`.
pub const fn raw_pressure_to_pa(raw: i32) -> u32 {
    if raw <= 0 {
        return 0;
    }
    let clamped = if raw > MAX_I24 {
        MAX_I24 as u32
    } else {
        raw as u32
    };
    ((clamped * 25) + 512) >> 10
}

/// Decodes a 2-byte little-endian `TEMP_OUT_L..=TEMP_OUT_H` burst into a signed 16-bit
/// temperature count (`100 LSB/°C`, directly in hundredths of a degree Celsius).
pub const fn decode_raw_temp(buf: [u8; 2]) -> i16 {
    i16::from_le_bytes(buf)
}

/// Converts a raw signed 16-bit temperature count (`100 LSB/°C`) to hundredths of a degree Celsius
/// (`°C * 100`).
pub const fn raw_temp_to_c_x100(raw: i16) -> i16 {
    raw
}

/// Converts a raw signed 16-bit temperature count (`100 LSB/°C`) to exact millicelsius (`mC`).
pub const fn raw_temp_to_mc(raw: i16) -> i32 {
    (raw as i32) * 10
}

/// Decodes a coherent 5-byte `PRESS_OUT_XL..=TEMP_OUT_H` (`0x28..=0x2C`) burst into a
/// [`Measurement`] using pure 32-bit integer arithmetic (zero float, zero division).
pub const fn decode_measurement(buf: [u8; 5]) -> Measurement {
    let raw_p = decode_raw_pressure([buf[0], buf[1], buf[2]]);
    let raw_t = decode_raw_temp([buf[3], buf[4]]);
    Measurement {
        pressure_pa: raw_pressure_to_pa(raw_p),
        temp_c_x100: raw_temp_to_c_x100(raw_t),
        temp_mc: raw_temp_to_mc(raw_t),
    }
}

/// Generic STMicroelectronics LPS22HB I2C barometric pressure and internal temperature sensor
/// driver.
#[derive(Debug)]
pub struct Lps22hb<I> {
    bus: I,
    address: u8,
    odr: OutputDataRate,
    lpf: LowPassFilter,
    ctrl_reg1: u8,
    ctrl_reg2: u8,
    ctrl_reg3: u8,
    fifo_ctrl: u8,
    interrupt_cfg: u8,
    res_conf: u8,
}

impl<I> Lps22hb<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` (`0x5C` or `0x5D`) with LPS22HB power-on
    /// shadow defaults (`CTRL_REG1 = 0x00`, `CTRL_REG2 = 0x10` with `IF_ADD_INC = 1`, `OneShot`,
    /// LPF disabled), without touching hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is neither [`DEFAULT_ADDRESS`]
    /// (`0x5C`) nor [`ALT_ADDRESS`] (`0x5D`).
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            odr: OutputDataRate::OneShot,
            lpf: LowPassFilter::Disabled,
            ctrl_reg1: 0x00,
            ctrl_reg2: reg::CTRL2_IF_ADD_INC,
            ctrl_reg3: 0x00,
            fifo_ctrl: 0x00,
            interrupt_cfg: 0x00,
            res_conf: 0x00,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x5C`) with LPS22HB power-on shadow defaults.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            odr: OutputDataRate::OneShot,
            lpf: LowPassFilter::Disabled,
            ctrl_reg1: 0x00,
            ctrl_reg2: reg::CTRL2_IF_ADD_INC,
            ctrl_reg3: 0x00,
            fifo_ctrl: 0x00,
            interrupt_cfg: 0x00,
            res_conf: 0x00,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the cached [`OutputDataRate`].
    pub const fn odr(&self) -> OutputDataRate {
        self.odr
    }

    /// Returns the cached [`LowPassFilter`] setting.
    pub const fn lpf(&self) -> LowPassFilter {
        self.lpf
    }

    /// Returns `true` when Block Data Update (`CTRL_REG1.BDU`) is cached as enabled.
    pub const fn bdu_enabled(&self) -> bool {
        (self.ctrl_reg1 & reg::CTRL1_BDU) != 0
    }

    /// Returns `true` when low-current mode (`RES_CONF.LC_EN`) is cached as enabled.
    pub const fn low_current_enabled(&self) -> bool {
        (self.res_conf & reg::RES_CONF_LC_EN) != 0
    }

    /// Shadow of [`reg::CTRL_REG1`] (`0x10`).
    pub const fn ctrl_reg1_shadow(&self) -> u8 {
        self.ctrl_reg1
    }

    /// Shadow of [`reg::CTRL_REG2`] (`0x11`, always has `IF_ADD_INC` set).
    pub const fn ctrl_reg2_shadow(&self) -> u8 {
        self.ctrl_reg2
    }

    /// Shadow of [`reg::CTRL_REG3`] (`0x12`).
    pub const fn ctrl_reg3_shadow(&self) -> u8 {
        self.ctrl_reg3
    }

    /// Shadow of [`reg::FIFO_CTRL`] (`0x14`).
    pub const fn fifo_ctrl_shadow(&self) -> u8 {
        self.fifo_ctrl
    }

    /// Shadow of [`reg::INTERRUPT_CFG`] (`0x0B`).
    pub const fn interrupt_cfg_shadow(&self) -> u8 {
        self.interrupt_cfg
    }

    /// Shadow of [`reg::RES_CONF`] (`0x1A`).
    pub const fn res_conf_shadow(&self) -> u8 {
        self.res_conf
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

    const fn next_ctrl1_for_odr(&self, odr: OutputDataRate) -> u8 {
        (self.ctrl_reg1 & !reg::CTRL1_ODR_MASK) | odr.bits()
    }

    const fn next_ctrl1_for_lpf(&self, lpf: LowPassFilter) -> u8 {
        (self.ctrl_reg1 & !reg::CTRL1_LPFP_MASK) | lpf.bits()
    }

    const fn next_ctrl1_for_bdu(&self, enable: bool) -> u8 {
        if enable {
            self.ctrl_reg1 | reg::CTRL1_BDU
        } else {
            self.ctrl_reg1 & !reg::CTRL1_BDU
        }
    }

    const fn next_ctrl2_for_fifo(cfg: FifoConfig) -> u8 {
        let fifo_en = if cfg.mode.enables_fifo() {
            reg::CTRL2_FIFO_EN
        } else {
            0
        };
        let stop_on_fth = if cfg.mode.enables_fifo() && cfg.stop_on_watermark {
            reg::CTRL2_STOP_ON_FTH
        } else {
            0
        };
        reg::CTRL2_IF_ADD_INC | fifo_en | stop_on_fth
    }

    fn reset_shadows(&mut self) {
        self.odr = OutputDataRate::OneShot;
        self.lpf = LowPassFilter::Disabled;
        self.ctrl_reg1 = 0x00;
        self.ctrl_reg2 = reg::CTRL2_IF_ADD_INC;
        self.ctrl_reg3 = 0x00;
        self.fifo_ctrl = 0x00;
        self.interrupt_cfg = 0x00;
        self.res_conf = 0x00;
    }
}

impl<I: I2c> Lps22hb<I> {
    /// Reads [`reg::WHO_AM_I`] (`0x0F`).
    pub fn read_who_am_i(&mut self) -> Result<u8> {
        self.read_reg(reg::WHO_AM_I)
    }

    /// Reads [`reg::WHO_AM_I`] and verifies it equals [`WHO_AM_I`] (`0xB1`).
    ///
    /// Returns `Err(Status::NO_DEVICE)` on ID mismatch.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_who_am_i()?;
        if id != WHO_AM_I {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Validates `config`, probes `WHO_AM_I` (`0xB1`), enters power-down (`ODR = OneShot`) so
    /// [`reg::RES_CONF`] can be updated safely per DS11122 Section 9.14, configures `RES_CONF`,
    /// `CTRL_REG2` (keeping `IF_ADD_INC` set), and `FIFO_CTRL`, and finally writes `CTRL_REG1`
    /// with the requested ODR, low-pass filter, and `BDU`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `config.fifo.watermark >
    /// 31`. Returns `Err(Status::NO_DEVICE)` on ID mismatch without writing any configuration
    /// register. Shadow registers update only after each bus write succeeds.
    pub fn init(&mut self, config: Config) -> Result<()> {
        let fifo_ctrl = config.fifo.encode_fifo_ctrl()?;
        let ctrl1 = config.encode_ctrl1();
        let ctrl2 = config.encode_ctrl2();
        let res_conf = config.encode_res_conf();

        let _ = self.probe()?;

        // Enter power-down before modifying RES_CONF per DS11122 Section 9.14.
        self.write_reg(reg::CTRL_REG1, 0x00)?;
        self.ctrl_reg1 = 0x00;
        self.odr = OutputDataRate::OneShot;
        self.lpf = LowPassFilter::Disabled;

        self.write_reg(reg::RES_CONF, res_conf)?;
        self.res_conf = res_conf;

        self.write_reg(reg::CTRL_REG2, ctrl2)?;
        self.ctrl_reg2 = ctrl2;

        self.write_reg(reg::FIFO_CTRL, fifo_ctrl)?;
        self.fifo_ctrl = fifo_ctrl;

        self.write_reg(reg::CTRL_REG1, ctrl1)?;
        self.ctrl_reg1 = ctrl1;
        self.odr = config.odr;
        self.lpf = config.lpf;
        Ok(())
    }

    /// Issues a software reset (`CTRL_REG2.SWRESET = 1`, keeping `IF_ADD_INC = 1`) and resets all
    /// cached shadow registers to LPS22HB power-on defaults upon success.
    ///
    /// Leaves shadow state unchanged on bus error.
    pub fn soft_reset(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL_REG2, reg::CTRL2_IF_ADD_INC | reg::CTRL2_SWRESET)?;
        self.reset_shadows();
        Ok(())
    }

    /// Triggers internal calibration memory reboot (`CTRL_REG2.BOOT = 1`, self-clearing bit),
    /// preserving `IF_ADD_INC`, `FIFO_EN`, and `STOP_ON_FTH`.
    pub fn reboot_memory(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL_REG2, self.ctrl_reg2 | reg::CTRL2_BOOT)
    }

    /// Sets [`OutputDataRate`] (`CTRL_REG1[6:4]`), preserving LPF and `BDU`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_odr(&mut self, odr: OutputDataRate) -> Result<()> {
        let next = self.next_ctrl1_for_odr(odr);
        self.write_reg(reg::CTRL_REG1, next)?;
        self.ctrl_reg1 = next;
        self.odr = odr;
        Ok(())
    }

    /// Places the sensor in power-down / one-shot mode (`ODR = OneShot`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_power_down(&mut self) -> Result<()> {
        self.set_odr(OutputDataRate::OneShot)
    }

    /// Sets the pressure [`LowPassFilter`] (`CTRL_REG1[3:2]`), preserving ODR and `BDU`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_low_pass_filter(&mut self, lpf: LowPassFilter) -> Result<()> {
        let next = self.next_ctrl1_for_lpf(lpf);
        self.write_reg(reg::CTRL_REG1, next)?;
        self.ctrl_reg1 = next;
        self.lpf = lpf;
        Ok(())
    }

    /// Reads [`reg::LPFP_RES`] (`0x33`) to reset the internal low-pass filter state and avoid
    /// startup transients (DS11122 Section 9.23).
    pub fn reset_low_pass_filter(&mut self) -> Result<u8> {
        self.read_reg(reg::LPFP_RES)
    }

    /// Enables or disables Block Data Update (`CTRL_REG1.BDU`, bit 1).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_bdu(&mut self, enable: bool) -> Result<()> {
        let next = self.next_ctrl1_for_bdu(enable);
        self.write_reg(reg::CTRL_REG1, next)?;
        self.ctrl_reg1 = next;
        Ok(())
    }

    /// Enables (`true`) or disables (`false`) low-current mode (`RES_CONF.LC_EN`).
    ///
    /// Per DS11122 Section 9.14, `RES_CONF` may only be modified while the sensor is in
    /// power-down (`ODR = OneShot`). If continuous conversions are currently active, this method
    /// temporarily sets `ODR = OneShot`, updates `RES_CONF`, and restores `CTRL_REG1`. Shadow
    /// registers update only after each bus write succeeds.
    pub fn set_low_current_mode(&mut self, enable: bool) -> Result<()> {
        let next_res = if enable { reg::RES_CONF_LC_EN } else { 0x00 };
        if self.odr != OutputDataRate::OneShot {
            let saved_odr = self.odr;
            let saved_ctrl1 = self.ctrl_reg1;
            let power_down_ctrl1 = saved_ctrl1 & !reg::CTRL1_ODR_MASK;
            self.write_reg(reg::CTRL_REG1, power_down_ctrl1)?;
            self.ctrl_reg1 = power_down_ctrl1;
            self.odr = OutputDataRate::OneShot;

            self.write_reg(reg::RES_CONF, next_res)?;
            self.res_conf = next_res;

            self.write_reg(reg::CTRL_REG1, saved_ctrl1)?;
            self.ctrl_reg1 = saved_ctrl1;
            self.odr = saved_odr;
        } else {
            self.write_reg(reg::RES_CONF, next_res)?;
            self.res_conf = next_res;
        }
        Ok(())
    }

    /// Triggers a single pressure + temperature conversion (`CTRL_REG2.ONE_SHOT = 1`,
    /// self-clearing bit) while keeping `IF_ADD_INC`, `FIFO_EN`, and `STOP_ON_FTH` intact.
    ///
    /// Poll [`status`](Self::status) or [`data_ready`](Self::data_ready) until conversion
    /// completes.
    pub fn trigger_one_shot(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL_REG2, self.ctrl_reg2 | reg::CTRL2_ONE_SHOT)
    }

    /// Reads data status flags from [`reg::STATUS`] (`0x27`).
    pub fn status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg(reg::STATUS)?))
    }

    /// Returns `true` when [`reg::STATUS`] reports both new pressure and temperature data
    /// (`P_DA` and `T_DA`).
    pub fn data_ready(&mut self) -> Result<bool> {
        Ok(self.status()?.both_data_ready())
    }

    /// Returns `true` when [`reg::STATUS`] reports new pressure data (`P_DA`).
    pub fn pressure_data_ready(&mut self) -> Result<bool> {
        Ok(self.status()?.pressure_data_ready())
    }

    /// Returns `true` when [`reg::STATUS`] reports new temperature data (`T_DA`).
    pub fn temp_data_ready(&mut self) -> Result<bool> {
        Ok(self.status()?.temp_data_ready())
    }

    /// Configures the 32-level hardware FIFO (`FIFO_CTRL`, `CTRL_REG2.FIFO_EN`, and
    /// `CTRL_REG2.STOP_ON_FTH`), always keeping `CTRL_REG2.IF_ADD_INC` set.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `cfg.watermark > 31`.
    /// Shadow registers update only after each bus write succeeds.
    pub fn set_fifo_config(&mut self, cfg: FifoConfig) -> Result<()> {
        let next_fifo = cfg.encode_fifo_ctrl()?;
        let next_ctrl2 = Self::next_ctrl2_for_fifo(cfg);

        if cfg.mode.enables_fifo() {
            if next_ctrl2 != self.ctrl_reg2 {
                self.write_reg(reg::CTRL_REG2, next_ctrl2)?;
                self.ctrl_reg2 = next_ctrl2;
            }
            self.write_reg(reg::FIFO_CTRL, next_fifo)?;
            self.fifo_ctrl = next_fifo;
        } else {
            self.write_reg(reg::FIFO_CTRL, next_fifo)?;
            self.fifo_ctrl = next_fifo;
            if next_ctrl2 != self.ctrl_reg2 {
                self.write_reg(reg::CTRL_REG2, next_ctrl2)?;
                self.ctrl_reg2 = next_ctrl2;
            }
        }
        Ok(())
    }

    /// Reads [`reg::FIFO_STATUS`] (`0x26`) and decodes watermark, overrun, and unread entry count.
    pub fn read_fifo_status(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(self.read_reg(reg::FIFO_STATUS)?))
    }

    /// Drains up to `out.len().min(32)` buffered pressure + temperature entries from the hardware
    /// FIFO into `out` without allocating, returning the number of entries written.
    ///
    /// Each entry is read as a coherent 5-byte auto-increment burst across
    /// `PRESS_OUT_XL..=TEMP_OUT_H` (`0x28..=0x2C`) per DS11122 Section 6.4.
    pub fn read_fifo_burst(&mut self, out: &mut [Measurement]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let status = self.read_fifo_status()?;
        let count = (status.entries as usize).min(FIFO_DEPTH).min(out.len());
        let mut idx = 0;
        while idx < count {
            out[idx] = self.read_measurement()?;
            idx += 1;
        }
        Ok(count)
    }

    /// Writes the signed 16-bit pressure offset (`RPDS_L..=RPDS_H`, `0x18..=0x19`) in a single
    /// auto-increment transaction.
    pub fn set_pressure_offset_rpds(&mut self, offset: i16) -> Result<()> {
        let [lo, hi] = offset.to_le_bytes();
        self.bus
            .write(self.address, &[reg::RPDS_L, lo, hi])
            .map_err(i2c_status)
    }

    /// Reads the signed 16-bit pressure offset (`RPDS_L..=RPDS_H`, `0x18..=0x19`).
    pub fn read_pressure_offset_rpds(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::RPDS_L, &mut buf)?;
        Ok(i16::from_le_bytes(buf))
    }

    /// Writes the 24-bit signed reference pressure (`REF_P_XL..=REF_P_H`, `0x15..=0x17`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `raw` is outside signed
    /// 24-bit range (`-8_388_608..=8_388_607`).
    pub fn set_reference_pressure(&mut self, raw: i32) -> Result<()> {
        if !(MIN_I24..=MAX_I24).contains(&raw) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bytes = raw.to_le_bytes();
        self.bus
            .write(self.address, &[reg::REF_P_XL, bytes[0], bytes[1], bytes[2]])
            .map_err(i2c_status)
    }

    /// Reads the 24-bit signed reference pressure (`REF_P_XL..=REF_P_H`, `0x15..=0x17`).
    pub fn read_reference_pressure(&mut self) -> Result<i32> {
        let mut buf = [0u8; 3];
        self.read_burst(reg::REF_P_XL, &mut buf)?;
        Ok(decode_raw_pressure(buf))
    }

    /// Writes the unsigned 15-bit pressure interrupt threshold (`THS_P_L..=THS_P_H`,
    /// `0x0C..=0x0D`, `16 LSB/hPa`, range `0..=32767`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `threshold > 0x7FFF`.
    pub fn set_pressure_threshold(&mut self, threshold: u16) -> Result<()> {
        if threshold > reg::THS_P_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [lo, hi] = threshold.to_le_bytes();
        self.bus
            .write(self.address, &[reg::THS_P_L, lo, hi])
            .map_err(i2c_status)
    }

    /// Reads the unsigned 15-bit pressure interrupt threshold (`THS_P_L..=THS_P_H`, `0x0C..=0x0D`).
    pub fn read_pressure_threshold(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::THS_P_L, &mut buf)?;
        Ok(u16::from_le_bytes(buf) & reg::THS_P_MAX)
    }

    /// Writes differential pressure interrupt settings to [`reg::INTERRUPT_CFG`] (`0x0B`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_interrupt_config(&mut self, cfg: InterruptConfig) -> Result<()> {
        let next = cfg.encode();
        self.write_reg(reg::INTERRUPT_CFG, next)?;
        self.interrupt_cfg = next;
        Ok(())
    }

    /// Writes `INT_DRDY` pin routing and pad control flags to [`reg::CTRL_REG3`] (`0x12`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_int_pin_routing(&mut self, mask: u8) -> Result<()> {
        self.write_reg(reg::CTRL_REG3, mask)?;
        self.ctrl_reg3 = mask;
        Ok(())
    }

    /// Reads (and clears if latched) [`reg::INT_SOURCE`] (`0x25`).
    pub fn read_int_source(&mut self) -> Result<IntSource> {
        Ok(IntSource(self.read_reg(reg::INT_SOURCE)?))
    }

    /// Reads the raw 24-bit signed pressure count via a 3-byte burst at [`reg::PRESS_OUT_XL`]
    /// (`0x28..=0x2A`).
    pub fn read_raw_pressure(&mut self) -> Result<i32> {
        let mut buf = [0u8; 3];
        self.read_burst(reg::PRESS_OUT_XL, &mut buf)?;
        Ok(decode_raw_pressure(buf))
    }

    /// Reads atmospheric pressure in whole pascals (`Pa`) via a 3-byte burst at
    /// [`reg::PRESS_OUT_XL`] (`0x28..=0x2A`).
    pub fn read_pressure_pa(&mut self) -> Result<u32> {
        self.read_raw_pressure().map(raw_pressure_to_pa)
    }

    /// Reads the raw 16-bit signed temperature count (`100 LSB/°C`) via a 2-byte burst at
    /// [`reg::TEMP_OUT_L`] (`0x2B..=0x2C`).
    pub fn read_raw_temp(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::TEMP_OUT_L, &mut buf)?;
        Ok(decode_raw_temp(buf))
    }

    /// Reads temperature in hundredths of a degree Celsius (`°C * 100`) via a 2-byte burst at
    /// [`reg::TEMP_OUT_L`] (`0x2B..=0x2C`).
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        self.read_raw_temp().map(raw_temp_to_c_x100)
    }

    /// Reads temperature in exact millicelsius (`mC`) via a 2-byte burst at [`reg::TEMP_OUT_L`]
    /// (`0x2B..=0x2C`).
    pub fn read_temp_mc(&mut self) -> Result<i32> {
        self.read_raw_temp().map(raw_temp_to_mc)
    }

    /// Reads one coherent pressure and temperature [`Measurement`] in a single 5-byte
    /// auto-increment burst at [`reg::PRESS_OUT_XL`] (`0x28..=0x2C`).
    pub fn read_measurement(&mut self) -> Result<Measurement> {
        let mut buf = [0u8; 5];
        self.read_burst(reg::PRESS_OUT_XL, &mut buf)?;
        Ok(decode_measurement(buf))
    }

    /// Reads one coherent [`BaroSample`] via a 5-byte burst at [`reg::PRESS_OUT_XL`]
    /// (`0x28..=0x2C`).
    pub fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        self.read_measurement().map(Measurement::to_baro_sample)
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

impl<I: I2c> Barometer for Lps22hb<I> {
    fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        Lps22hb::read_baro_fixed(self)
    }
}

impl<I: I2c> TempSensor for Lps22hb<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Lps22hb::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Lps22hb<I> {
    /// Async twin of [`read_who_am_i`](Self::read_who_am_i).
    pub async fn read_who_am_i_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::WHO_AM_I).await
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<u8> {
        let id = self.read_who_am_i_async().await?;
        if id != WHO_AM_I {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, config: Config) -> Result<()> {
        let fifo_ctrl = config.fifo.encode_fifo_ctrl()?;
        let ctrl1 = config.encode_ctrl1();
        let ctrl2 = config.encode_ctrl2();
        let res_conf = config.encode_res_conf();

        let _ = self.probe_async().await?;

        self.write_reg_async(reg::CTRL_REG1, 0x00).await?;
        self.ctrl_reg1 = 0x00;
        self.odr = OutputDataRate::OneShot;
        self.lpf = LowPassFilter::Disabled;

        self.write_reg_async(reg::RES_CONF, res_conf).await?;
        self.res_conf = res_conf;

        self.write_reg_async(reg::CTRL_REG2, ctrl2).await?;
        self.ctrl_reg2 = ctrl2;

        self.write_reg_async(reg::FIFO_CTRL, fifo_ctrl).await?;
        self.fifo_ctrl = fifo_ctrl;

        self.write_reg_async(reg::CTRL_REG1, ctrl1).await?;
        self.ctrl_reg1 = ctrl1;
        self.odr = config.odr;
        self.lpf = config.lpf;
        Ok(())
    }

    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG2, reg::CTRL2_IF_ADD_INC | reg::CTRL2_SWRESET)
            .await?;
        self.reset_shadows();
        Ok(())
    }

    /// Async twin of [`reboot_memory`](Self::reboot_memory).
    pub async fn reboot_memory_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG2, self.ctrl_reg2 | reg::CTRL2_BOOT)
            .await
    }

    /// Async twin of [`set_odr`](Self::set_odr).
    pub async fn set_odr_async(&mut self, odr: OutputDataRate) -> Result<()> {
        let next = self.next_ctrl1_for_odr(odr);
        self.write_reg_async(reg::CTRL_REG1, next).await?;
        self.ctrl_reg1 = next;
        self.odr = odr;
        Ok(())
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self) -> Result<()> {
        self.set_odr_async(OutputDataRate::OneShot).await
    }

    /// Async twin of [`set_low_pass_filter`](Self::set_low_pass_filter).
    pub async fn set_low_pass_filter_async(&mut self, lpf: LowPassFilter) -> Result<()> {
        let next = self.next_ctrl1_for_lpf(lpf);
        self.write_reg_async(reg::CTRL_REG1, next).await?;
        self.ctrl_reg1 = next;
        self.lpf = lpf;
        Ok(())
    }

    /// Async twin of [`reset_low_pass_filter`](Self::reset_low_pass_filter).
    pub async fn reset_low_pass_filter_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::LPFP_RES).await
    }

    /// Async twin of [`set_bdu`](Self::set_bdu).
    pub async fn set_bdu_async(&mut self, enable: bool) -> Result<()> {
        let next = self.next_ctrl1_for_bdu(enable);
        self.write_reg_async(reg::CTRL_REG1, next).await?;
        self.ctrl_reg1 = next;
        Ok(())
    }

    /// Async twin of [`set_low_current_mode`](Self::set_low_current_mode).
    pub async fn set_low_current_mode_async(&mut self, enable: bool) -> Result<()> {
        let next_res = if enable { reg::RES_CONF_LC_EN } else { 0x00 };
        if self.odr != OutputDataRate::OneShot {
            let saved_odr = self.odr;
            let saved_ctrl1 = self.ctrl_reg1;
            let power_down_ctrl1 = saved_ctrl1 & !reg::CTRL1_ODR_MASK;
            self.write_reg_async(reg::CTRL_REG1, power_down_ctrl1)
                .await?;
            self.ctrl_reg1 = power_down_ctrl1;
            self.odr = OutputDataRate::OneShot;

            self.write_reg_async(reg::RES_CONF, next_res).await?;
            self.res_conf = next_res;

            self.write_reg_async(reg::CTRL_REG1, saved_ctrl1).await?;
            self.ctrl_reg1 = saved_ctrl1;
            self.odr = saved_odr;
        } else {
            self.write_reg_async(reg::RES_CONF, next_res).await?;
            self.res_conf = next_res;
        }
        Ok(())
    }

    /// Async twin of [`trigger_one_shot`](Self::trigger_one_shot).
    pub async fn trigger_one_shot_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG2, self.ctrl_reg2 | reg::CTRL2_ONE_SHOT)
            .await
    }

    /// Async twin of [`status`](Self::status).
    pub async fn status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg_async(reg::STATUS).await?))
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<bool> {
        Ok(self.status_async().await?.both_data_ready())
    }

    /// Async twin of [`pressure_data_ready`](Self::pressure_data_ready).
    pub async fn pressure_data_ready_async(&mut self) -> Result<bool> {
        Ok(self.status_async().await?.pressure_data_ready())
    }

    /// Async twin of [`temp_data_ready`](Self::temp_data_ready).
    pub async fn temp_data_ready_async(&mut self) -> Result<bool> {
        Ok(self.status_async().await?.temp_data_ready())
    }

    /// Async twin of [`set_fifo_config`](Self::set_fifo_config).
    pub async fn set_fifo_config_async(&mut self, cfg: FifoConfig) -> Result<()> {
        let next_fifo = cfg.encode_fifo_ctrl()?;
        let next_ctrl2 = Self::next_ctrl2_for_fifo(cfg);

        if cfg.mode.enables_fifo() {
            if next_ctrl2 != self.ctrl_reg2 {
                self.write_reg_async(reg::CTRL_REG2, next_ctrl2).await?;
                self.ctrl_reg2 = next_ctrl2;
            }
            self.write_reg_async(reg::FIFO_CTRL, next_fifo).await?;
            self.fifo_ctrl = next_fifo;
        } else {
            self.write_reg_async(reg::FIFO_CTRL, next_fifo).await?;
            self.fifo_ctrl = next_fifo;
            if next_ctrl2 != self.ctrl_reg2 {
                self.write_reg_async(reg::CTRL_REG2, next_ctrl2).await?;
                self.ctrl_reg2 = next_ctrl2;
            }
        }
        Ok(())
    }

    /// Async twin of [`read_fifo_status`](Self::read_fifo_status).
    pub async fn read_fifo_status_async(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(
            self.read_reg_async(reg::FIFO_STATUS).await?,
        ))
    }

    /// Async twin of [`read_fifo_burst`](Self::read_fifo_burst).
    pub async fn read_fifo_burst_async(&mut self, out: &mut [Measurement]) -> Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        let status = self.read_fifo_status_async().await?;
        let count = (status.entries as usize).min(FIFO_DEPTH).min(out.len());
        let mut idx = 0;
        while idx < count {
            out[idx] = self.read_measurement_async().await?;
            idx += 1;
        }
        Ok(count)
    }

    /// Async twin of [`set_pressure_offset_rpds`](Self::set_pressure_offset_rpds).
    pub async fn set_pressure_offset_rpds_async(&mut self, offset: i16) -> Result<()> {
        let [lo, hi] = offset.to_le_bytes();
        self.bus
            .write(self.address, &[reg::RPDS_L, lo, hi])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_pressure_offset_rpds`](Self::read_pressure_offset_rpds).
    pub async fn read_pressure_offset_rpds_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::RPDS_L, &mut buf).await?;
        Ok(i16::from_le_bytes(buf))
    }

    /// Async twin of [`set_reference_pressure`](Self::set_reference_pressure).
    pub async fn set_reference_pressure_async(&mut self, raw: i32) -> Result<()> {
        if !(MIN_I24..=MAX_I24).contains(&raw) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let bytes = raw.to_le_bytes();
        self.bus
            .write(self.address, &[reg::REF_P_XL, bytes[0], bytes[1], bytes[2]])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_reference_pressure`](Self::read_reference_pressure).
    pub async fn read_reference_pressure_async(&mut self) -> Result<i32> {
        let mut buf = [0u8; 3];
        self.read_burst_async(reg::REF_P_XL, &mut buf).await?;
        Ok(decode_raw_pressure(buf))
    }

    /// Async twin of [`set_pressure_threshold`](Self::set_pressure_threshold).
    pub async fn set_pressure_threshold_async(&mut self, threshold: u16) -> Result<()> {
        if threshold > reg::THS_P_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        let [lo, hi] = threshold.to_le_bytes();
        self.bus
            .write(self.address, &[reg::THS_P_L, lo, hi])
            .await
            .map_err(i2c_status)
    }

    /// Async twin of [`read_pressure_threshold`](Self::read_pressure_threshold).
    pub async fn read_pressure_threshold_async(&mut self) -> Result<u16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::THS_P_L, &mut buf).await?;
        Ok(u16::from_le_bytes(buf) & reg::THS_P_MAX)
    }

    /// Async twin of [`set_interrupt_config`](Self::set_interrupt_config).
    pub async fn set_interrupt_config_async(&mut self, cfg: InterruptConfig) -> Result<()> {
        let next = cfg.encode();
        self.write_reg_async(reg::INTERRUPT_CFG, next).await?;
        self.interrupt_cfg = next;
        Ok(())
    }

    /// Async twin of [`set_int_pin_routing`](Self::set_int_pin_routing).
    pub async fn set_int_pin_routing_async(&mut self, mask: u8) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG3, mask).await?;
        self.ctrl_reg3 = mask;
        Ok(())
    }

    /// Async twin of [`read_int_source`](Self::read_int_source).
    pub async fn read_int_source_async(&mut self) -> Result<IntSource> {
        Ok(IntSource(self.read_reg_async(reg::INT_SOURCE).await?))
    }

    /// Async twin of [`read_raw_pressure`](Self::read_raw_pressure).
    pub async fn read_raw_pressure_async(&mut self) -> Result<i32> {
        let mut buf = [0u8; 3];
        self.read_burst_async(reg::PRESS_OUT_XL, &mut buf).await?;
        Ok(decode_raw_pressure(buf))
    }

    /// Async twin of [`read_pressure_pa`](Self::read_pressure_pa).
    pub async fn read_pressure_pa_async(&mut self) -> Result<u32> {
        self.read_raw_pressure_async().await.map(raw_pressure_to_pa)
    }

    /// Async twin of [`read_raw_temp`](Self::read_raw_temp).
    pub async fn read_raw_temp_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::TEMP_OUT_L, &mut buf).await?;
        Ok(decode_raw_temp(buf))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        self.read_raw_temp_async().await.map(raw_temp_to_c_x100)
    }

    /// Async twin of [`read_temp_mc`](Self::read_temp_mc).
    pub async fn read_temp_mc_async(&mut self) -> Result<i32> {
        self.read_raw_temp_async().await.map(raw_temp_to_mc)
    }

    /// Async twin of [`read_measurement`](Self::read_measurement).
    pub async fn read_measurement_async(&mut self) -> Result<Measurement> {
        let mut buf = [0u8; 5];
        self.read_burst_async(reg::PRESS_OUT_XL, &mut buf).await?;
        Ok(decode_measurement(buf))
    }

    /// Async twin of [`read_baro_fixed`](Self::read_baro_fixed).
    pub async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        self.read_measurement_async()
            .await
            .map(Measurement::to_baro_sample)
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncBarometer for Lps22hb<I> {
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        Lps22hb::read_baro_fixed_async(self).await
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Lps22hb<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Lps22hb::read_temp_c_x100_async(self).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_and_identity_constants_match_ds11122() {
        assert_eq!(DEFAULT_ADDRESS, 0x5C);
        assert_eq!(ALT_ADDRESS, 0x5D);
        assert_eq!(WHO_AM_I, 0xB1);
        assert_eq!(FIFO_DEPTH, 32);
        assert!(is_valid_address(DEFAULT_ADDRESS));
        assert!(is_valid_address(ALT_ADDRESS));
        for bad in [0x00u8, 0x18, 0x5B, 0x5E, 0x76, 0x77, 0xFF] {
            assert!(!is_valid_address(bad));
        }
    }

    #[test]
    fn pressure_decode_and_pure_integer_pa_scaling_are_exact() {
        // 24-bit signed little-endian decoding.
        assert_eq!(decode_raw_pressure([0x00, 0x00, 0x00]), 0);
        assert_eq!(decode_raw_pressure([0x01, 0x00, 0x00]), 1);
        assert_eq!(decode_raw_pressure([0xFF, 0xFF, 0xFF]), -1);
        assert_eq!(decode_raw_pressure([0xFF, 0xFF, 0x7F]), MAX_I24);
        assert_eq!(decode_raw_pressure([0x00, 0x00, 0x80]), MIN_I24);
        // 1013.25 hPa * 4096 = 4_150_272 = 0x3F5400 -> [0x00, 0x54, 0x3F].
        assert_eq!(decode_raw_pressure([0x00, 0x54, 0x3F]), 4_150_272);

        // Exact integer Pa conversion via ((raw * 25) + 512) >> 10.
        assert_eq!(raw_pressure_to_pa(i32::MIN), 0);
        assert_eq!(raw_pressure_to_pa(MIN_I24), 0);
        assert_eq!(raw_pressure_to_pa(-1), 0);
        assert_eq!(raw_pressure_to_pa(0), 0);
        assert_eq!(raw_pressure_to_pa(20), 0);
        assert_eq!(raw_pressure_to_pa(21), 1);
        assert_eq!(raw_pressure_to_pa(4_096), 100);
        // Operating range bounds: 260 hPa and 1260 hPa.
        assert_eq!(raw_pressure_to_pa(260 * 4_096), 26_000);
        assert_eq!(raw_pressure_to_pa(1_013 * 4_096 + 1_024), 101_325);
        assert_eq!(raw_pressure_to_pa(1_260 * 4_096), 126_000);
        // Max 24-bit signed and arbitrary i32::MAX never overflow.
        assert_eq!(raw_pressure_to_pa(MAX_I24), 204_800);
        assert_eq!(raw_pressure_to_pa(i32::MAX), 204_800);
    }

    #[test]
    fn temp_and_five_byte_measurement_decode_match_ds11122() {
        assert_eq!(decode_raw_temp(0i16.to_le_bytes()), 0);
        assert_eq!(decode_raw_temp(2_525i16.to_le_bytes()), 2_525);
        assert_eq!(decode_raw_temp((-4_000i16).to_le_bytes()), -4_000);
        assert_eq!(decode_raw_temp(8_500i16.to_le_bytes()), 8_500);

        assert_eq!(raw_temp_to_c_x100(2_525), 2_525);
        assert_eq!(raw_temp_to_mc(2_525), 25_250);
        assert_eq!(raw_temp_to_mc(-4_000), -40_000);
        assert_eq!(raw_temp_to_mc(i16::MIN), -327_680);
        assert_eq!(raw_temp_to_mc(i16::MAX), 327_670);

        // 1013.25 hPa (0x3F5400) + 25.25 °C (0x09DD).
        let buf = [0x00, 0x54, 0x3F, 0xDD, 0x09];
        let m = decode_measurement(buf);
        assert_eq!(
            m,
            Measurement {
                pressure_pa: 101_325,
                temp_c_x100: 2_525,
                temp_mc: 25_250,
            }
        );
        assert_eq!(
            m.to_baro_sample(),
            BaroSample {
                pressure_pa: 101_325,
                temp_c_x100: 2_525,
            }
        );
    }

    #[test]
    fn register_encodings_and_status_decoders_match_ds11122() {
        // Default Config: Hz25, LPF disabled, BDU = true, normal current, FIFO bypass.
        let def = Config::default();
        assert_eq!(def.odr, OutputDataRate::Hz25);
        assert_eq!(def.lpf, LowPassFilter::Disabled);
        assert!(def.bdu);
        assert!(!def.low_current);
        assert_eq!(def.encode_ctrl1(), 0x32);
        assert_eq!(def.encode_ctrl2(), reg::CTRL2_IF_ADD_INC);
        assert_eq!(def.encode_ctrl2() & reg::CTRL2_I2C_DIS, 0);
        assert_eq!(def.encode_res_conf(), 0x00);

        // All ODR and LPF bit encodings.
        assert_eq!(OutputDataRate::OneShot.bits(), 0x00);
        assert_eq!(OutputDataRate::Hz1.bits(), 0x10);
        assert_eq!(OutputDataRate::Hz10.bits(), 0x20);
        assert_eq!(OutputDataRate::Hz25.bits(), 0x30);
        assert_eq!(OutputDataRate::Hz50.bits(), 0x40);
        assert_eq!(OutputDataRate::Hz75.bits(), 0x50);
        assert_eq!(LowPassFilter::Disabled.bits(), 0x00);
        assert_eq!(LowPassFilter::OdrDiv9.bits(), 0x08);
        assert_eq!(LowPassFilter::OdrDiv20.bits(), 0x0C);

        let full_cfg = Config {
            odr: OutputDataRate::Hz75,
            lpf: LowPassFilter::OdrDiv20,
            bdu: true,
            low_current: true,
            fifo: FifoConfig {
                mode: FifoMode::DynamicStream,
                watermark: 24,
                stop_on_watermark: true,
            },
        };
        assert_eq!(full_cfg.encode_ctrl1(), 0x50 | 0x0C | reg::CTRL1_BDU);
        assert_eq!(
            full_cfg.encode_ctrl2(),
            reg::CTRL2_FIFO_EN | reg::CTRL2_STOP_ON_FTH | reg::CTRL2_IF_ADD_INC
        );
        assert_eq!(full_cfg.encode_ctrl2() & reg::CTRL2_I2C_DIS, 0);
        assert_eq!(full_cfg.encode_res_conf(), reg::RES_CONF_LC_EN);
        assert_eq!(full_cfg.fifo.encode_fifo_ctrl(), Ok(0xC0 | 24));

        // All FIFO mode codes and watermark validation.
        assert_eq!(FifoMode::Bypass.bits(), 0x00);
        assert!(!FifoMode::Bypass.enables_fifo());
        for (mode, expected) in [
            (FifoMode::Fifo, 0x20u8),
            (FifoMode::Stream, 0x40),
            (FifoMode::StreamToFifo, 0x60),
            (FifoMode::BypassToStream, 0x80),
            (FifoMode::DynamicStream, 0xC0),
            (FifoMode::BypassToFifo, 0xE0),
        ] {
            assert_eq!(mode.bits(), expected);
            assert!(mode.enables_fifo());
        }
        assert_eq!(
            FifoConfig {
                mode: FifoMode::Stream,
                watermark: 31,
                stop_on_watermark: false,
            }
            .encode_fifo_ctrl(),
            Ok(0x40 | 31)
        );
        assert_eq!(
            FifoConfig {
                mode: FifoMode::Stream,
                watermark: 32,
                stop_on_watermark: false,
            }
            .encode_fifo_ctrl(),
            Err(Status::INVALID_ARGUMENT)
        );

        // FIFO status decoding (0, mid, full 32, clamped garbage).
        let empty = FifoStatus::from_raw(0x00);
        assert!(empty.is_empty() && !empty.fth_reached && !empty.overrun && empty.entries == 0);
        assert_eq!(
            FifoStatus::from_raw(reg::FIFO_STATUS_FTH | 17),
            FifoStatus {
                fth_reached: true,
                overrun: false,
                entries: 17,
            }
        );
        assert_eq!(
            FifoStatus::from_raw(reg::FIFO_STATUS_FTH | reg::FIFO_STATUS_OVR | 32),
            FifoStatus {
                fth_reached: true,
                overrun: true,
                entries: 32,
            }
        );
        assert_eq!(FifoStatus::from_raw(0x3F).entries, 32);

        // InterruptConfig encoding.
        assert_eq!(InterruptConfig::default().encode(), 0x00);
        assert_eq!(
            InterruptConfig {
                autorifp: true,
                reset_arp: true,
                autozero: true,
                reset_az: true,
                diff_en: true,
                latched: true,
                low_event: true,
                high_event: true,
            }
            .encode(),
            0xFF
        );

        // StatusFlags and IntSource decoders.
        let st =
            StatusFlags(reg::STATUS_T_OR | reg::STATUS_P_OR | reg::STATUS_T_DA | reg::STATUS_P_DA);
        assert_eq!(st.raw(), 0x33);
        assert!(st.temp_overrun() && st.pressure_overrun());
        assert!(st.temp_data_ready() && st.pressure_data_ready() && st.both_data_ready());
        assert!(!StatusFlags(reg::STATUS_P_DA).both_data_ready());

        let isrc = IntSource(
            reg::INT_SRC_BOOT_STATUS | reg::INT_SRC_IA | reg::INT_SRC_PL | reg::INT_SRC_PH,
        );
        assert_eq!(isrc.raw(), 0x87);
        assert!(
            isrc.boot_running() && isrc.active() && isrc.pressure_low() && isrc.pressure_high()
        );
    }
}
