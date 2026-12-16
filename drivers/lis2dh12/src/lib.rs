//! Generic, board-agnostic STMicroelectronics LIS2DH12 3-axis digital accelerometer and internal
//! temperature sensor driver over I2C (`0x18` with `SA0` low, `0x19` with `SA0` high).
//!
//! Status: `untested on board`.
//!
//! Register map (`0x07`, `0x0C..=0x0D`, `0x0F`, `0x1E..=0x3F`), fixed device ID (`0x33`), 7-bit
//! I2C addresses (`0x18` / `0x19`), I2C sub-address auto-increment (`0x80`), operating modes
//! (`LowPower` 8-bit, `Normal` 10-bit, `HighRes` 12-bit), full-scale ranges (`±2g`, `±4g`, `±8g`,
//! `±16g`), output data rates (`PowerDown`, `1..=400 Hz`, `1.620 kHz` low-power, `1.344 / 5.376 kHz`),
//! Block Data Update (`BDU`), 32-level hardware FIFO (`Bypass`, `Fifo`, `Stream`, `StreamToFifo`),
//! high-pass filter, dual inertial/threshold interrupts (`INT1` / `INT2`), click/double-click
//! detection, sleep-to-wake activity detection, and internal temperature readout follow the
//! STMicroelectronics LIS2DH12 Datasheet (DS10175).
//!
//! Multi-byte reads (`OUT_X_L..=OUT_Z_H` and `OUT_TEMP_L..=OUT_TEMP_H`) set bit 7
//! ([`AUTO_INC_BIT`] = `0x80`) on the I2C sub-address byte to enable hardware auto-increment.
//! Raw signed 16-bit left-justified little-endian acceleration counts are converted to signed
//! integer milli-g (`mg`) using exact pure-32-bit arithmetic right shifts and integer
//! multiplication per DS10175 Table 4, with zero floating-point operations, zero 64-bit divisions,
//! and zero steady-state allocations.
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

/// Default 7-bit I2C address with `SDO/SA0` tied low (`0011000b`).
pub const DEFAULT_ADDRESS: u8 = 0x18;
/// Alternate 7-bit I2C address with `SDO/SA0` tied high (`0011001b`).
pub const ALT_ADDRESS: u8 = 0x19;
/// Fixed device identifier read from [`reg::WHO_AM_I`] (`0x0F`).
pub const WHO_AM_I: u8 = 0x33;
/// Maximum number of 3-axis samples held by the hardware FIFO.
pub const FIFO_DEPTH: usize = 32;
/// MSB set on the I2C sub-address byte to enable multi-byte register auto-increment (DS10175
/// Section 6.1.1).
pub const AUTO_INC_BIT: u8 = 0x80;

/// Returns `true` when `address` is one of the two LIS2DH12 7-bit I2C addresses (`0x18` or `0x19`).
pub const fn is_valid_address(address: u8) -> bool {
    address == DEFAULT_ADDRESS || address == ALT_ADDRESS
}

/// STMicroelectronics LIS2DH12 register addresses and bit masks (DS10175 Table 19 & Section 8).
pub mod reg {
    /// Auxiliary status register (`TOR[6]`, `TDA[2]`, read-only).
    pub const STATUS_REG_AUX: u8 = 0x07;
    /// Internal temperature output low byte (read-only).
    pub const OUT_TEMP_L: u8 = 0x0C;
    /// Internal temperature output high byte (read-only).
    pub const OUT_TEMP_H: u8 = 0x0D;
    /// Device identification register (read-only, fixed [`crate::WHO_AM_I`] = `0x33`).
    pub const WHO_AM_I: u8 = 0x0F;
    /// Control register 0 (`SDO_PU_DISC[7]`, bit 4 fixed `1`; reset `0x10`).
    pub const CTRL_REG0: u8 = 0x1E;
    /// Temperature sensor configuration (`TEMP_EN[7:6]`; `0xC0` = enabled, `0x00` = disabled).
    pub const TEMP_CFG_REG: u8 = 0x1F;
    /// Control register 1 (`ODR[7:4]`, `LPen[3]`, `Zen[2]`, `Yen[1]`, `Xen[0]`; reset `0x07`).
    pub const CTRL_REG1: u8 = 0x20;
    /// Control register 2 (`HPM[7:6]`, `HPCF[5:4]`, `FDS[3]`, `HPCLICK[2]`, `HP_IA2[1]`,
    /// `HP_IA1[0]`; reset `0x00`).
    pub const CTRL_REG2: u8 = 0x21;
    /// Control register 3 (`INT1` pin routing; reset `0x00`).
    pub const CTRL_REG3: u8 = 0x22;
    /// Control register 4 (`BDU[7]`, `BLE[6]`, `FS[5:4]`, `HR[3]`, `ST[2:1]`, `SIM[0]`;
    /// reset `0x00`).
    pub const CTRL_REG4: u8 = 0x23;
    /// Control register 5 (`BOOT[7]`, `FIFO_EN[6]`, `LIR_INT1[3]`, `D4D_INT1[2]`, `LIR_INT2[1]`,
    /// `D4D_INT2[0]`; reset `0x00`).
    pub const CTRL_REG5: u8 = 0x24;
    /// Control register 6 (`INT2` pin routing and `INT_POLARITY[1]`; reset `0x00`).
    pub const CTRL_REG6: u8 = 0x25;
    /// Reference value for interrupt generation / HPF reset on read (reset `0x00`).
    pub const REFERENCE: u8 = 0x26;
    /// Output data status register (`ZYXOR..=XDA`, read-only).
    pub const STATUS_REG: u8 = 0x27;
    /// X-axis acceleration low byte (left-justified two's complement LE).
    pub const OUT_X_L: u8 = 0x28;
    /// X-axis acceleration high byte.
    pub const OUT_X_H: u8 = 0x29;
    /// Y-axis acceleration low byte.
    pub const OUT_Y_L: u8 = 0x2A;
    /// Y-axis acceleration high byte.
    pub const OUT_Y_H: u8 = 0x2B;
    /// Z-axis acceleration low byte.
    pub const OUT_Z_L: u8 = 0x2C;
    /// Z-axis acceleration high byte.
    pub const OUT_Z_H: u8 = 0x2D;
    /// Hardware FIFO control (`FM[7:6]`, `TR[5]`, `FTH[4:0]`; reset `0x00`).
    pub const FIFO_CTRL_REG: u8 = 0x2E;
    /// Hardware FIFO status (`WTM[7]`, `OVRN_FIFO[6]`, `EMPTY[5]`, `FSS[4:0]`, read-only).
    pub const FIFO_SRC_REG: u8 = 0x2F;
    /// Interrupt 1 configuration (`AOI[7]`, `6D[6]`, `ZHIE..=XLIE`).
    pub const INT1_CFG: u8 = 0x30;
    /// Interrupt 1 source flags (`IA[6]`, `ZH..=XL`, read-only; reading clears latch).
    pub const INT1_SRC: u8 = 0x31;
    /// Interrupt 1 threshold (`THS[6:0]`, `0..=127`).
    pub const INT1_THS: u8 = 0x32;
    /// Interrupt 1 minimum duration (`D[6:0]`, `0..=127`).
    pub const INT1_DURATION: u8 = 0x33;
    /// Interrupt 2 configuration (`AOI[7]`, `6D[6]`, `ZHIE..=XLIE`).
    pub const INT2_CFG: u8 = 0x34;
    /// Interrupt 2 source flags (`IA[6]`, `ZH..=XL`, read-only; reading clears latch).
    pub const INT2_SRC: u8 = 0x35;
    /// Interrupt 2 threshold (`THS[6:0]`, `0..=127`).
    pub const INT2_THS: u8 = 0x36;
    /// Interrupt 2 minimum duration (`D[6:0]`, `0..=127`).
    pub const INT2_DURATION: u8 = 0x37;
    /// Click / double-click detection configuration (`ZD..=XS`, bits `5:0`).
    pub const CLICK_CFG: u8 = 0x38;
    /// Click detection source flags (`IA[6]`, `DCLICK[5]`, `SCLICK[4]`, `Sign[3]`, `Z..=X`,
    /// read-only).
    pub const CLICK_SRC: u8 = 0x39;
    /// Click threshold (`LIR_Click[7]`, `Ths[6:0]`).
    pub const CLICK_THS: u8 = 0x3A;
    /// Click time limit (`TLI[6:0]`, `0..=127`).
    pub const TIME_LIMIT: u8 = 0x3B;
    /// Click time latency (`TLA[7:0]`).
    pub const TIME_LATENCY: u8 = 0x3C;
    /// Click time window (`TW[7:0]`).
    pub const TIME_WINDOW: u8 = 0x3D;
    /// Sleep-to-wake / return-to-sleep activation threshold (`Acth[6:0]`, `0..=127`).
    pub const ACT_THS: u8 = 0x3E;
    /// Sleep-to-wake / return-to-sleep duration (`ActD[7:0]`).
    pub const ACT_DUR: u8 = 0x3F;

    // `STATUS_REG_AUX` (0x07) bit masks.
    /// Temperature data overrun (`TOR`, bit 6).
    pub const AUX_TOR: u8 = 1 << 6;
    /// New temperature data available (`TDA`, bit 2).
    pub const AUX_TDA: u8 = 1 << 2;

    // `CTRL_REG0` (0x1E) bit masks.
    /// Disconnect internal pull-up on `SDO/SA0` pin (`SDO_PU_DISC`, bit 7).
    pub const CTRL0_SDO_PU_DISC: u8 = 1 << 7;
    /// Mandatory default value in `CTRL_REG0` (`bit 4` must remain `1` per DS10175 Table 24).
    pub const CTRL0_REQUIRED: u8 = 0x10;

    // `TEMP_CFG_REG` (0x1F) values.
    /// Enable internal temperature sensor (`TEMP_EN[1:0] = 0b11`).
    pub const TEMP_CFG_ENABLE: u8 = 0xC0;
    /// Disable internal temperature sensor (`TEMP_EN[1:0] = 0b00`).
    pub const TEMP_CFG_DISABLE: u8 = 0x00;

    // `CTRL_REG1` (0x20) bit masks.
    /// Bit shift for the 4-bit ODR field (`bits 7..=4`).
    pub const CTRL1_ODR_SHIFT: u8 = 4;
    /// Output data rate mask (`bits 7..=4`).
    pub const CTRL1_ODR_MASK: u8 = 0xF0;
    /// Low-power mode enable (`LPen`, bit 3).
    pub const CTRL1_LPEN: u8 = 1 << 3;
    /// Z-axis enable (`Zen`, bit 2).
    pub const CTRL1_ZEN: u8 = 1 << 2;
    /// Y-axis enable (`Yen`, bit 1).
    pub const CTRL1_YEN: u8 = 1 << 1;
    /// X-axis enable (`Xen`, bit 0).
    pub const CTRL1_XEN: u8 = 1 << 0;
    /// All three axes enabled (`Zen | Yen | Xen` = `0x07`).
    pub const CTRL1_XYZ_EN: u8 = CTRL1_ZEN | CTRL1_YEN | CTRL1_XEN;

    // `CTRL_REG2` (0x21) bit masks.
    /// High-pass filter mode shift (`HPM[1:0]`, bits `7..=6`).
    pub const CTRL2_HPM_SHIFT: u8 = 6;
    /// High-pass filter cutoff shift (`HPCF[1:0]`, bits `5..=4`).
    pub const CTRL2_HPCF_SHIFT: u8 = 4;
    /// Maximum valid `HPCF` cutoff code (`0..=3`).
    pub const CTRL2_HPCF_MAX: u8 = 0x03;
    /// Filtered data selection (`FDS`, bit 3).
    pub const CTRL2_FDS: u8 = 1 << 3;
    /// High-pass filter enabled for CLICK function (`HPCLICK`, bit 2).
    pub const CTRL2_HPCLICK: u8 = 1 << 2;
    /// High-pass filter enabled for AOI on interrupt 2 (`HP_IA2`, bit 1).
    pub const CTRL2_HP_IA2: u8 = 1 << 1;
    /// High-pass filter enabled for AOI on interrupt 1 (`HP_IA1`, bit 0).
    pub const CTRL2_HP_IA1: u8 = 1 << 0;

    // `CTRL_REG3` (0x22) bit masks (`INT1` pin routing).
    /// Route CLICK interrupt to `INT1` (`I1_CLICK`, bit 7).
    pub const CTRL3_I1_CLICK: u8 = 1 << 7;
    /// Route IA1 interrupt to `INT1` (`I1_IA1`, bit 6).
    pub const CTRL3_I1_IA1: u8 = 1 << 6;
    /// Route IA2 interrupt to `INT1` (`I1_IA2`, bit 5).
    pub const CTRL3_I1_IA2: u8 = 1 << 5;
    /// Route ZYXDA data-ready interrupt to `INT1` (`I1_ZYXDA`, bit 4).
    pub const CTRL3_I1_ZYXDA: u8 = 1 << 4;
    /// Route FIFO watermark interrupt to `INT1` (`I1_WTM`, bit 2).
    pub const CTRL3_I1_WTM: u8 = 1 << 2;
    /// Route FIFO overrun interrupt to `INT1` (`I1_OVERRUN`, bit 1).
    pub const CTRL3_I1_OVERRUN: u8 = 1 << 1;
    /// Valid writable bit mask in `CTRL_REG3` (bits 3 and 0 are reserved `0`).
    pub const CTRL3_MASK: u8 = CTRL3_I1_CLICK
        | CTRL3_I1_IA1
        | CTRL3_I1_IA2
        | CTRL3_I1_ZYXDA
        | CTRL3_I1_WTM
        | CTRL3_I1_OVERRUN;

    // `CTRL_REG4` (0x23) bit masks.
    /// Block Data Update (`BDU`, bit 7): hold output registers until both LSB and MSB are read.
    pub const CTRL4_BDU: u8 = 1 << 7;
    /// Big/Little Endian data selection (`BLE`, bit 6; `0` = little-endian, only in HR mode).
    pub const CTRL4_BLE: u8 = 1 << 6;
    /// Full-scale range field mask (`FS[5:4]`).
    pub const CTRL4_FS_MASK: u8 = 0x30;
    /// High-resolution output mode (`HR`, bit 3; 12-bit when `LPen = 0`).
    pub const CTRL4_HR: u8 = 1 << 3;
    /// Self-test enable field mask (`ST[2:1]`).
    pub const CTRL4_ST_MASK: u8 = 0x06;
    /// 3-wire SPI interface mode (`SIM`, bit 0; unused over I2C).
    pub const CTRL4_SIM: u8 = 1 << 0;

    // `CTRL_REG5` (0x24) bit masks.
    /// Reboot memory content (`BOOT`, bit 7, self-clearing).
    pub const CTRL5_BOOT: u8 = 1 << 7;
    /// Hardware FIFO enable (`FIFO_EN`, bit 6).
    pub const CTRL5_FIFO_EN: u8 = 1 << 6;
    /// Latch interrupt request on `INT1_SRC` (`LIR_INT1`, bit 3).
    pub const CTRL5_LIR_INT1: u8 = 1 << 3;
    /// Enable 4D detection on `INT1` when `6D = 1` (`D4D_INT1`, bit 2).
    pub const CTRL5_D4D_INT1: u8 = 1 << 2;
    /// Latch interrupt request on `INT2_SRC` (`LIR_INT2`, bit 1).
    pub const CTRL5_LIR_INT2: u8 = 1 << 1;
    /// Enable 4D detection on `INT2` when `6D = 1` (`D4D_INT2`, bit 0).
    pub const CTRL5_D4D_INT2: u8 = 1 << 0;

    // `CTRL_REG6` (0x25) bit masks (`INT2` pin routing and global interrupt polarity).
    /// Route CLICK interrupt to `INT2` (`I2_CLICK`, bit 7).
    pub const CTRL6_I2_CLICK: u8 = 1 << 7;
    /// Route IA1 interrupt to `INT2` (`I2_IA1`, bit 6).
    pub const CTRL6_I2_IA1: u8 = 1 << 6;
    /// Route IA2 interrupt to `INT2` (`I2_IA2`, bit 5).
    pub const CTRL6_I2_IA2: u8 = 1 << 5;
    /// Route boot status to `INT2` (`I2_BOOT`, bit 4).
    pub const CTRL6_I2_BOOT: u8 = 1 << 4;
    /// Route activity interrupt to `INT2` (`I2_ACT`, bit 3).
    pub const CTRL6_I2_ACT: u8 = 1 << 3;
    /// `INT1` and `INT2` pin polarity (`0` = active-high, `1` = active-low; bit 1).
    pub const CTRL6_INT_POLARITY: u8 = 1 << 1;
    /// Valid writable bit mask in `CTRL_REG6` (bits 2 and 0 are reserved `0`).
    pub const CTRL6_MASK: u8 = CTRL6_I2_CLICK
        | CTRL6_I2_IA1
        | CTRL6_I2_IA2
        | CTRL6_I2_BOOT
        | CTRL6_I2_ACT
        | CTRL6_INT_POLARITY;

    // `STATUS_REG` (0x27) bit masks.
    /// X-, Y-, and Z-axis data overrun (`ZYXOR`, bit 7).
    pub const STATUS_ZYXOR: u8 = 1 << 7;
    /// Z-axis data overrun (`ZOR`, bit 6).
    pub const STATUS_ZOR: u8 = 1 << 6;
    /// Y-axis data overrun (`YOR`, bit 5).
    pub const STATUS_YOR: u8 = 1 << 5;
    /// X-axis data overrun (`XOR`, bit 4).
    pub const STATUS_XOR: u8 = 1 << 4;
    /// New X-, Y-, and Z-axis data available (`ZYXDA`, bit 3).
    pub const STATUS_ZYXDA: u8 = 1 << 3;
    /// New Z-axis data available (`ZDA`, bit 2).
    pub const STATUS_ZDA: u8 = 1 << 2;
    /// New Y-axis data available (`YDA`, bit 1).
    pub const STATUS_YDA: u8 = 1 << 1;
    /// New X-axis data available (`XDA`, bit 0).
    pub const STATUS_XDA: u8 = 1 << 0;

    // `FIFO_CTRL_REG` (0x2E) bit masks.
    /// FIFO mode shift (`FM[1:0]`, bits `7..=6`).
    pub const FIFO_CTRL_FM_SHIFT: u8 = 6;
    /// Trigger selection (`TR`, bit 5: `0` = `INT1`, `1` = `INT2`).
    pub const FIFO_CTRL_TR_INT2: u8 = 1 << 5;
    /// Watermark threshold mask (`FTH[4:0]`, `0..=31`).
    pub const FIFO_CTRL_FTH_MASK: u8 = 0x1F;

    // `FIFO_SRC_REG` (0x2F) bit masks.
    /// FIFO watermark reached (`WTM`, bit 7).
    pub const FIFO_SRC_WTM: u8 = 1 << 7;
    /// FIFO completely filled / overrun (`OVRN_FIFO`, bit 6).
    pub const FIFO_SRC_OVRN: u8 = 1 << 6;
    /// FIFO empty (`EMPTY`, bit 5).
    pub const FIFO_SRC_EMPTY: u8 = 1 << 5;
    /// FIFO stored sample count field mask (`FSS[4:0]`, bits `4..=0`).
    pub const FIFO_SRC_FSS_MASK: u8 = 0x1F;

    // `INT1_CFG` (0x30) and `INT2_CFG` (0x34) bit masks.
    /// AND/OR combination of interrupt events (`AOI`, bit 7).
    pub const INT_CFG_AOI: u8 = 1 << 7;
    /// 6-direction detection function enabled (`6D`, bit 6).
    pub const INT_CFG_6D: u8 = 1 << 6;
    /// Enable interrupt generation on Z high event (`ZHIE`, bit 5).
    pub const INT_CFG_ZHIE: u8 = 1 << 5;
    /// Enable interrupt generation on Z low event (`ZLIE`, bit 4).
    pub const INT_CFG_ZLIE: u8 = 1 << 4;
    /// Enable interrupt generation on Y high event (`YHIE`, bit 3).
    pub const INT_CFG_YHIE: u8 = 1 << 3;
    /// Enable interrupt generation on Y low event (`YLIE`, bit 2).
    pub const INT_CFG_YLIE: u8 = 1 << 2;
    /// Enable interrupt generation on X high event (`XHIE`, bit 1).
    pub const INT_CFG_XHIE: u8 = 1 << 1;
    /// Enable interrupt generation on X low event (`XLIE`, bit 0).
    pub const INT_CFG_XLIE: u8 = 1 << 0;

    // `INT1_SRC` (0x31) and `INT2_SRC` (0x35) bit masks.
    /// Interrupt active (`IA`, bit 6).
    pub const INT_SRC_IA: u8 = 1 << 6;
    /// Z high event occurred (`ZH`, bit 5).
    pub const INT_SRC_ZH: u8 = 1 << 5;
    /// Z low event occurred (`ZL`, bit 4).
    pub const INT_SRC_ZL: u8 = 1 << 4;
    /// Y high event occurred (`YH`, bit 3).
    pub const INT_SRC_YH: u8 = 1 << 3;
    /// Y low event occurred (`YL`, bit 2).
    pub const INT_SRC_YL: u8 = 1 << 2;
    /// X high event occurred (`XH`, bit 1).
    pub const INT_SRC_XH: u8 = 1 << 1;
    /// X low event occurred (`XL`, bit 0).
    pub const INT_SRC_XL: u8 = 1 << 0;

    /// Maximum 7-bit unsigned value for `INTx_THS`, `INTx_DURATION`, `CLICK_THS`, `TIME_LIMIT`,
    /// and `ACT_THS` (`0..=127`).
    pub const SEVEN_BIT_MAX: u8 = 0x7F;

    // `CLICK_CFG` (0x38) bit masks.
    /// Enable double-click on Z axis (`ZD`, bit 5).
    pub const CLICK_CFG_ZD: u8 = 1 << 5;
    /// Enable single-click on Z axis (`ZS`, bit 4).
    pub const CLICK_CFG_ZS: u8 = 1 << 4;
    /// Enable double-click on Y axis (`YD`, bit 3).
    pub const CLICK_CFG_YD: u8 = 1 << 3;
    /// Enable single-click on Y axis (`YS`, bit 2).
    pub const CLICK_CFG_YS: u8 = 1 << 2;
    /// Enable double-click on X axis (`XD`, bit 1).
    pub const CLICK_CFG_XD: u8 = 1 << 1;
    /// Enable single-click on X axis (`XS`, bit 0).
    pub const CLICK_CFG_XS: u8 = 1 << 0;
    /// Valid writable bits in `CLICK_CFG` (`bits 5..=0`).
    pub const CLICK_CFG_MASK: u8 = 0x3F;

    // `CLICK_SRC` (0x39) bit masks.
    /// Click interrupt active (`IA`, bit 6).
    pub const CLICK_SRC_IA: u8 = 1 << 6;
    /// Double-click detection enabled / detected (`DCLICK`, bit 5).
    pub const CLICK_SRC_DCLICK: u8 = 1 << 5;
    /// Single-click detection enabled / detected (`SCLICK`, bit 4).
    pub const CLICK_SRC_SCLICK: u8 = 1 << 4;
    /// Click detection sign (`0` = positive, `1` = negative; `Sign`, bit 3).
    pub const CLICK_SRC_SIGN: u8 = 1 << 3;
    /// Z click detected (`Z`, bit 2).
    pub const CLICK_SRC_Z: u8 = 1 << 2;
    /// Y click detected (`Y`, bit 1).
    pub const CLICK_SRC_Y: u8 = 1 << 1;
    /// X click detected (`X`, bit 0).
    pub const CLICK_SRC_X: u8 = 1 << 0;

    // `CLICK_THS` (0x3A) bit masks.
    /// Latch click interrupt until `CLICK_SRC` is read (`LIR_Click`, bit 7).
    pub const CLICK_THS_LIR: u8 = 1 << 7;
}

/// Operating resolution / power mode (`CTRL_REG1.LPen` and `CTRL_REG4.HR`, DS10175 Table 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PowerMode {
    /// Low-power 8-bit left-justified mode (`LPen = 1`, `HR = 0`).
    LowPower,
    /// Normal 10-bit left-justified mode (`LPen = 0`, `HR = 0`, hardware reset default).
    Normal,
    /// High-resolution 12-bit left-justified mode (`LPen = 0`, `HR = 1`, [`AccelConfig`] default).
    #[default]
    HighRes,
}

impl PowerMode {
    /// Arithmetic right-shift applied to raw left-justified 16-bit acceleration counts.
    pub const fn accel_right_shift(self) -> u8 {
        match self {
            Self::HighRes => 4,
            Self::Normal => 6,
            Self::LowPower => 8,
        }
    }

    /// Arithmetic right-shift applied to raw left-justified 16-bit temperature counts
    /// (10-bit `0.25 °C/LSB` in Normal/HighRes, 8-bit `1 °C/LSB` in LowPower; DS10175 Section 3.7).
    pub const fn temp_right_shift(self) -> u8 {
        match self {
            Self::LowPower => 8,
            Self::Normal | Self::HighRes => 6,
        }
    }

    /// Encodes the `CTRL_REG1.LPen` bit (`0x08` for `LowPower`, `0x00` otherwise).
    pub const fn lpen_bit(self) -> u8 {
        match self {
            Self::LowPower => reg::CTRL1_LPEN,
            Self::Normal | Self::HighRes => 0,
        }
    }

    /// Encodes the `CTRL_REG4.HR` bit (`0x08` for `HighRes`, `0x00` otherwise).
    pub const fn hr_bit(self) -> u8 {
        match self {
            Self::HighRes => reg::CTRL4_HR,
            Self::LowPower | Self::Normal => 0,
        }
    }
}

/// Full-scale acceleration measurement range (`CTRL_REG4[5:4]`, DS10175 Table 4 & Table 36).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Range {
    /// `±2g` (`FS = 00`, `CTRL_REG4[5:4] = 0x00`, power-on default).
    #[default]
    G2 = 0x00,
    /// `±4g` (`FS = 01`, `CTRL_REG4[5:4] = 0x10`).
    G4 = 0x10,
    /// `±8g` (`FS = 10`, `CTRL_REG4[5:4] = 0x20`).
    G8 = 0x20,
    /// `±16g` (`FS = 11`, `CTRL_REG4[5:4] = 0x30`).
    G16 = 0x30,
}

impl Range {
    /// Encodes the `CTRL_REG4.FS[5:4]` field (`0x00`, `0x10`, `0x20`, or `0x30`).
    pub const fn bits(self) -> u8 {
        self as u8
    }

    /// Returns the exact datasheet sensitivity in milli-g per shifted LSB (`mg/LSB`, DS10175
    /// Table 4).
    ///
    /// - `HighRes` (12-bit, `raw >> 4`): `1`, `2`, `4`, `12 mg/LSB` for `±2g`, `±4g`, `±8g`, `±16g`.
    /// - `Normal` (10-bit, `raw >> 6`): `4`, `8`, `16`, `48 mg/LSB` for `±2g`, `±4g`, `±8g`, `±16g`.
    /// - `LowPower` (8-bit, `raw >> 8`): `16`, `32`, `64`, `192 mg/LSB` for `±2g`, `±4g`, `±8g`,
    ///   `±16g`.
    pub const fn mg_per_lsb(self, mode: PowerMode) -> i32 {
        let base_hr = match self {
            Self::G2 => 1,
            Self::G4 => 2,
            Self::G8 => 4,
            Self::G16 => 12,
        };
        match mode {
            PowerMode::HighRes => base_hr,
            PowerMode::Normal => base_hr * 4,
            PowerMode::LowPower => base_hr * 16,
        }
    }
}

/// Output data rate codes (`CTRL_REG1[7:4]`, DS10175 Table 28).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum OutputDataRate {
    /// Power-down mode (`0b0000`, hardware reset default).
    PowerDown = 0x00,
    /// `1 Hz` (`0b0001`).
    Hz1 = 0x01,
    /// `10 Hz` (`0b0010`).
    Hz10 = 0x02,
    /// `25 Hz` (`0b0011`).
    Hz25 = 0x03,
    /// `50 Hz` (`0b0100`).
    Hz50 = 0x04,
    /// `100 Hz` (`0b0101`, [`AccelConfig`] default).
    #[default]
    Hz100 = 0x05,
    /// `200 Hz` (`0b0110`).
    Hz200 = 0x06,
    /// `400 Hz` (`0b0111`).
    Hz400 = 0x07,
    /// `1.620 kHz` — valid only in [`PowerMode::LowPower`] (`0b1000`).
    LowPowerHz1620 = 0x08,
    /// `1.344 kHz` in [`PowerMode::Normal`]/[`PowerMode::HighRes`], `5.376 kHz` in
    /// [`PowerMode::LowPower`] (`0b1001`).
    Hz1344OrLp5376 = 0x09,
}

impl OutputDataRate {
    /// Returns `true` if this ODR is permitted in `mode` (`LowPowerHz1620` requires
    /// [`PowerMode::LowPower`]).
    pub const fn is_valid_for_mode(self, mode: PowerMode) -> bool {
        !matches!(
            (self, mode),
            (Self::LowPowerHz1620, PowerMode::Normal | PowerMode::HighRes)
        )
    }

    /// Encodes [`reg::CTRL_REG1`] (`ODR[7:4] | LPen[3] | axes[2:0]`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `LowPowerHz1620` is paired with a non-low-power
    /// mode or if `axes` sets any bit outside `bits 2..=0` ([`reg::CTRL1_XYZ_EN`]).
    pub const fn encode_ctrl1(self, mode: PowerMode, axes: u8) -> Result<u8> {
        if !self.is_valid_for_mode(mode) || (axes & !reg::CTRL1_XYZ_EN) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(((self as u8) << reg::CTRL1_ODR_SHIFT) | mode.lpen_bit() | axes)
    }
}

/// Self-test selection (`CTRL_REG4.ST[2:1]`, DS10175 Table 37).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum SelfTest {
    /// Normal mode, self-test disabled (`0b00`).
    #[default]
    Normal = 0x00,
    /// Self-test 0 (`0b01`).
    SelfTest0 = 0x02,
    /// Self-test 1 (`0b10`).
    SelfTest1 = 0x04,
}

/// Hardware FIFO operating mode (`FIFO_CTRL_REG.FM[7:6]`, DS10175 Table 44).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum FifoMode {
    /// FIFO bypassed (`0b00`, power-on default).
    #[default]
    Bypass = 0b00,
    /// Collects up to 32 values, then stops until reset (`0b01`).
    Fifo = 0b01,
    /// Holds latest 32 values, overwriting oldest when full (`0b10`).
    Stream = 0b10,
    /// Streams until trigger event, then switches to FIFO mode (`0b11`).
    StreamToFifo = 0b11,
}

impl FifoMode {
    /// Returns `true` when `CTRL_REG5.FIFO_EN` must be enabled (`mode != FifoMode::Bypass`).
    pub const fn enables_fifo(self) -> bool {
        !matches!(self, Self::Bypass)
    }
}

/// Hardware FIFO control configuration (`FIFO_CTRL_REG`, `0x2E`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FifoConfig {
    /// FIFO operating mode (`FM[1:0]`).
    pub mode: FifoMode,
    /// Route trigger event to `INT2` (`true`) or `INT1` (`false`) (`TR`, bit 5).
    pub trigger_int2: bool,
    /// Watermark threshold (`FTH[4:0]`, `0..=31`).
    pub watermark: u8,
}

impl FifoConfig {
    /// Encodes [`reg::FIFO_CTRL_REG`].
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `watermark > 31`.
    pub const fn encode(self) -> Result<u8> {
        if self.watermark > reg::FIFO_CTRL_FTH_MASK {
            return Err(Status::INVALID_ARGUMENT);
        }
        let trig = if self.trigger_int2 {
            reg::FIFO_CTRL_TR_INT2
        } else {
            0
        };
        Ok(((self.mode as u8) << reg::FIFO_CTRL_FM_SHIFT) | trig | self.watermark)
    }
}

/// Decoded hardware FIFO status (`FIFO_SRC_REG`, `0x2F`, DS10175 Section 8.21).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FifoStatus {
    /// `true` when FIFO level meets or exceeds `FTH` (`WTM`, bit 7).
    pub watermark: bool,
    /// `true` when the 32-sample FIFO is completely full (`OVRN_FIFO`, bit 6).
    pub overrun: bool,
    /// `true` when the FIFO is empty (`EMPTY`, bit 5).
    pub empty: bool,
    /// Number of unread samples currently stored in the FIFO (`0..=32`).
    pub entries: u8,
}

impl FifoStatus {
    /// Decodes a raw [`reg::FIFO_SRC_REG`] byte.
    ///
    /// When `EMPTY` is set, `entries` is `0`. When `OVRN_FIFO` is set (and `EMPTY` is clear),
    /// the FIFO holds all `32` samples ([`FIFO_DEPTH`]). Otherwise `entries` is `FSS[4:0]`
    /// (`0..=31`).
    pub const fn from_raw(raw: u8) -> Self {
        let watermark = (raw & reg::FIFO_SRC_WTM) != 0;
        let overrun = (raw & reg::FIFO_SRC_OVRN) != 0;
        let empty = (raw & reg::FIFO_SRC_EMPTY) != 0;
        let fss = raw & reg::FIFO_SRC_FSS_MASK;
        let entries = if empty {
            0
        } else if overrun {
            FIFO_DEPTH as u8
        } else {
            fss
        };
        Self {
            watermark,
            overrun,
            empty,
            entries,
        }
    }
}

/// High-pass filter operating mode (`CTRL_REG2.HPM[7:6]`, DS10175 Table 32).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum HighPassMode {
    /// Normal mode, reset by reading [`reg::REFERENCE`] (`0b00`, power-on default).
    #[default]
    NormalReset = 0b00,
    /// Reference signal for filtering (`0b01`).
    Reference = 0b01,
    /// Normal mode (`0b10`).
    Normal = 0b10,
    /// Autoreset on interrupt event (`0b11`).
    Autoreset = 0b11,
}

/// High-pass filter configuration (`CTRL_REG2`, `0x21`, DS10175 Section 8.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HighPassConfig {
    /// Filter operating mode (`HPM[1:0]`).
    pub mode: HighPassMode,
    /// Cutoff frequency selection (`HPCF[1:0]`, `0..=3`).
    pub cutoff: u8,
    /// Route filtered data to output registers and FIFO (`FDS`, bit 3).
    pub fds: bool,
    /// Enable high-pass filter for CLICK function (`HPCLICK`, bit 2).
    pub hp_click: bool,
    /// Enable high-pass filter for AOI on interrupt 2 (`HP_IA2`, bit 1).
    pub hp_ia2: bool,
    /// Enable high-pass filter for AOI on interrupt 1 (`HP_IA1`, bit 0).
    pub hp_ia1: bool,
}

impl HighPassConfig {
    /// Encodes [`reg::CTRL_REG2`].
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `cutoff > 3`.
    pub const fn encode(self) -> Result<u8> {
        if self.cutoff > reg::CTRL2_HPCF_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        let fds = if self.fds { reg::CTRL2_FDS } else { 0 };
        let hp_click = if self.hp_click { reg::CTRL2_HPCLICK } else { 0 };
        let hp_ia2 = if self.hp_ia2 { reg::CTRL2_HP_IA2 } else { 0 };
        let hp_ia1 = if self.hp_ia1 { reg::CTRL2_HP_IA1 } else { 0 };
        Ok(((self.mode as u8) << reg::CTRL2_HPM_SHIFT)
            | (self.cutoff << reg::CTRL2_HPCF_SHIFT)
            | fds
            | hp_click
            | hp_ia2
            | hp_ia1)
    }
}

/// Selects between the two independent inertial/threshold interrupt engines (`INT1` and `INT2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntChannel {
    /// Interrupt generator 1 (`INT1_CFG..=INT1_DURATION`, `CTRL_REG5.LIR_INT1`).
    Int1,
    /// Interrupt generator 2 (`INT2_CFG..=INT2_DURATION`, `CTRL_REG5.LIR_INT2`).
    Int2,
}

impl IntChannel {
    const fn cfg_reg(self) -> u8 {
        match self {
            Self::Int1 => reg::INT1_CFG,
            Self::Int2 => reg::INT2_CFG,
        }
    }

    const fn src_reg(self) -> u8 {
        match self {
            Self::Int1 => reg::INT1_SRC,
            Self::Int2 => reg::INT2_SRC,
        }
    }

    const fn ths_reg(self) -> u8 {
        match self {
            Self::Int1 => reg::INT1_THS,
            Self::Int2 => reg::INT2_THS,
        }
    }

    const fn dur_reg(self) -> u8 {
        match self {
            Self::Int1 => reg::INT1_DURATION,
            Self::Int2 => reg::INT2_DURATION,
        }
    }

    const fn lir_bit(self) -> u8 {
        match self {
            Self::Int1 => reg::CTRL5_LIR_INT1,
            Self::Int2 => reg::CTRL5_LIR_INT2,
        }
    }
}

/// Configuration for inertial/threshold interrupt generator `INT1` or `INT2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct InterruptConfig {
    /// `INTx_CFG` bitmask (`AOI`, `6D`, `ZHIE`, `ZLIE`, `YHIE`, `YLIE`, `XHIE`, `XLIE`).
    pub cfg: u8,
    /// Unsigned 7-bit threshold (`INTx_THS[6:0]`, `0..=127`).
    pub threshold: u8,
    /// Unsigned 7-bit minimum duration in `1 / ODR` steps (`INTx_DURATION[6:0]`, `0..=127`).
    pub duration: u8,
    /// Latch interrupt request in `INTx_SRC` until read (`CTRL_REG5.LIR_INTx`).
    pub latched: bool,
}

impl InterruptConfig {
    /// Validates `threshold <= 127` and `duration <= 127`.
    pub const fn validate(self) -> Result<()> {
        if self.threshold > reg::SEVEN_BIT_MAX || self.duration > reg::SEVEN_BIT_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }
}

/// Source flags read from [`reg::INT1_SRC`] (`0x31`) or [`reg::INT2_SRC`] (`0x35`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct IntSource(pub u8);

impl IntSource {
    /// Returns the raw `INTx_SRC` register byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 6: one or more interrupt events have been generated (`IA`).
    pub const fn active(self) -> bool {
        (self.0 & reg::INT_SRC_IA) != 0
    }

    /// Bit 5: Z high event occurred (`ZH`).
    pub const fn z_high(self) -> bool {
        (self.0 & reg::INT_SRC_ZH) != 0
    }

    /// Bit 4: Z low event occurred (`ZL`).
    pub const fn z_low(self) -> bool {
        (self.0 & reg::INT_SRC_ZL) != 0
    }

    /// Bit 3: Y high event occurred (`YH`).
    pub const fn y_high(self) -> bool {
        (self.0 & reg::INT_SRC_YH) != 0
    }

    /// Bit 2: Y low event occurred (`YL`).
    pub const fn y_low(self) -> bool {
        (self.0 & reg::INT_SRC_YL) != 0
    }

    /// Bit 1: X high event occurred (`XH`).
    pub const fn x_high(self) -> bool {
        (self.0 & reg::INT_SRC_XH) != 0
    }

    /// Bit 0: X low event occurred (`XL`).
    pub const fn x_low(self) -> bool {
        (self.0 & reg::INT_SRC_XL) != 0
    }
}

/// Click and double-click detection parameters (`CLICK_CFG`, `CLICK_THS`, `TIME_LIMIT`,
/// `TIME_LATENCY`, `TIME_WINDOW`; DS10175 Sections 8.30..=8.35).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ClickConfig {
    /// Axis enable bitmask (`CLICK_CFG[5:0]`: `ZD`, `ZS`, `YD`, `YS`, `XD`, `XS`).
    pub cfg: u8,
    /// Click threshold (`CLICK_THS[6:0]`, `0..=127`).
    pub threshold: u8,
    /// Keep click interrupt active until `CLICK_SRC` is read (`CLICK_THS.LIR_Click`, bit 7).
    pub latched: bool,
    /// Maximum time above threshold (`TIME_LIMIT[6:0]`, `0..=127`, in `1 / ODR` steps).
    pub time_limit: u8,
    /// Quiet period after first click (`TIME_LATENCY`, `0..=255`, in `1 / ODR` steps).
    pub time_latency: u8,
    /// Window for second click detection (`TIME_WINDOW`, `0..=255`, in `1 / ODR` steps).
    pub time_window: u8,
}

impl ClickConfig {
    /// Validates `cfg <= 0x3F`, `threshold <= 127`, and `time_limit <= 127`, returning the encoded
    /// [`reg::CLICK_THS`] byte.
    pub const fn encode_click_ths(self) -> Result<u8> {
        if (self.cfg & !reg::CLICK_CFG_MASK) != 0
            || self.threshold > reg::SEVEN_BIT_MAX
            || self.time_limit > reg::SEVEN_BIT_MAX
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let lir = if self.latched { reg::CLICK_THS_LIR } else { 0 };
        Ok(lir | self.threshold)
    }
}

/// Source flags read from [`reg::CLICK_SRC`] (`0x39`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ClickSource(pub u8);

impl ClickSource {
    /// Returns the raw [`reg::CLICK_SRC`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 6: click interrupt active (`IA`).
    pub const fn active(self) -> bool {
        (self.0 & reg::CLICK_SRC_IA) != 0
    }

    /// Bit 5: double-click detected (`DCLICK`).
    pub const fn double_click(self) -> bool {
        (self.0 & reg::CLICK_SRC_DCLICK) != 0
    }

    /// Bit 4: single-click detected (`SCLICK`).
    pub const fn single_click(self) -> bool {
        (self.0 & reg::CLICK_SRC_SCLICK) != 0
    }

    /// Bit 3: click polarity (`false` = positive, `true` = negative; `Sign`).
    pub const fn negative(self) -> bool {
        (self.0 & reg::CLICK_SRC_SIGN) != 0
    }

    /// Bit 2: Z-axis click detected (`Z`).
    pub const fn z(self) -> bool {
        (self.0 & reg::CLICK_SRC_Z) != 0
    }

    /// Bit 1: Y-axis click detected (`Y`).
    pub const fn y(self) -> bool {
        (self.0 & reg::CLICK_SRC_Y) != 0
    }

    /// Bit 0: X-axis click detected (`X`).
    pub const fn x(self) -> bool {
        (self.0 & reg::CLICK_SRC_X) != 0
    }
}

/// Acceleration data status flags read from [`reg::STATUS_REG`] (`0x27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct StatusFlags(pub u8);

impl StatusFlags {
    /// Returns the raw [`reg::STATUS_REG`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 7: X-, Y-, and Z-axis data overrun (`ZYXOR`).
    pub const fn zyx_overrun(self) -> bool {
        (self.0 & reg::STATUS_ZYXOR) != 0
    }

    /// Bit 6: Z-axis data overrun (`ZOR`).
    pub const fn z_overrun(self) -> bool {
        (self.0 & reg::STATUS_ZOR) != 0
    }

    /// Bit 5: Y-axis data overrun (`YOR`).
    pub const fn y_overrun(self) -> bool {
        (self.0 & reg::STATUS_YOR) != 0
    }

    /// Bit 4: X-axis data overrun (`XOR`).
    pub const fn x_overrun(self) -> bool {
        (self.0 & reg::STATUS_XOR) != 0
    }

    /// Bit 3: new X-, Y-, and Z-axis data available (`ZYXDA`).
    pub const fn zyx_data_ready(self) -> bool {
        (self.0 & reg::STATUS_ZYXDA) != 0
    }

    /// Bit 2: new Z-axis data available (`ZDA`).
    pub const fn z_data_ready(self) -> bool {
        (self.0 & reg::STATUS_ZDA) != 0
    }

    /// Bit 1: new Y-axis data available (`YDA`).
    pub const fn y_data_ready(self) -> bool {
        (self.0 & reg::STATUS_YDA) != 0
    }

    /// Bit 0: new X-axis data available (`XDA`).
    pub const fn x_data_ready(self) -> bool {
        (self.0 & reg::STATUS_XDA) != 0
    }
}

/// Auxiliary temperature status flags read from [`reg::STATUS_REG_AUX`] (`0x07`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AuxStatus(pub u8);

impl AuxStatus {
    /// Returns the raw [`reg::STATUS_REG_AUX`] byte.
    pub const fn raw(self) -> u8 {
        self.0
    }

    /// Bit 6: temperature data overrun (`TOR`).
    pub const fn temp_overrun(self) -> bool {
        (self.0 & reg::AUX_TOR) != 0
    }

    /// Bit 2: new temperature data available (`TDA`).
    pub const fn temp_data_ready(self) -> bool {
        (self.0 & reg::AUX_TDA) != 0
    }
}

/// Configuration passed to [`Lis2dh12::init`].
///
/// [`Default`] selects `Range::G2`, `PowerMode::HighRes` (`1 mg/LSB`, 12-bit),
/// `OutputDataRate::Hz100`, all three axes enabled (`CTRL1_XYZ_EN`), `bdu = true`,
/// `temp_enable = false`, and `FifoMode::Bypass`.
///
/// Enabling `temp_enable` automatically forces `CTRL_REG4.BDU = 1` as required by DS10175
/// Section 3.7.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AccelConfig {
    /// Full-scale acceleration range (`CTRL_REG4.FS[5:4]`).
    pub range: Range,
    /// Operating power / resolution mode (`CTRL_REG1.LPen` and `CTRL_REG4.HR`).
    pub mode: PowerMode,
    /// Output data rate (`CTRL_REG1.ODR[7:4]`).
    pub odr: OutputDataRate,
    /// Enabled axes bitmask (`CTRL1_ZEN | CTRL1_YEN | CTRL1_XEN`, bits `2..=0`).
    pub axes: u8,
    /// Block Data Update (`CTRL_REG4.BDU`, forced `true` when `temp_enable` is `true`).
    pub bdu: bool,
    /// Enable the internal temperature sensor (`TEMP_CFG_REG = 0xC0`).
    pub temp_enable: bool,
    /// Hardware FIFO configuration (`FIFO_CTRL_REG` and `CTRL_REG5.FIFO_EN`).
    pub fifo: FifoConfig,
}

impl AccelConfig {
    /// Creates the default configuration: `±2g`, `HighRes` (12-bit, `1 mg/LSB`), `100 Hz`,
    /// XYZ enabled, `BDU = true`, temperature disabled, and FIFO bypass mode.
    pub const fn new() -> Self {
        Self {
            range: Range::G2,
            mode: PowerMode::HighRes,
            odr: OutputDataRate::Hz100,
            axes: reg::CTRL1_XYZ_EN,
            bdu: true,
            temp_enable: false,
            fifo: FifoConfig {
                mode: FifoMode::Bypass,
                trigger_int2: false,
                watermark: 0,
            },
        }
    }

    /// Encodes [`reg::CTRL_REG4`] (`BDU | FS[5:4] | HR`, little-endian, self-test off).
    ///
    /// Forces `BDU = 1` when `temp_enable` is `true` per DS10175 Section 3.7.
    pub const fn encode_ctrl4(self) -> u8 {
        let bdu = if self.bdu || self.temp_enable {
            reg::CTRL4_BDU
        } else {
            0
        };
        bdu | self.range.bits() | self.mode.hr_bit()
    }

    /// Encodes [`reg::TEMP_CFG_REG`] (`0xC0` when `temp_enable` is `true`, `0x00` otherwise).
    pub const fn encode_temp_cfg(self) -> u8 {
        if self.temp_enable {
            reg::TEMP_CFG_ENABLE
        } else {
            reg::TEMP_CFG_DISABLE
        }
    }
}

impl Default for AccelConfig {
    fn default() -> Self {
        Self::new()
    }
}

/// Decodes a 6-byte little-endian `OUT_X_L..=OUT_Z_H` burst into raw left-justified signed
/// `[x, y, z]` counts.
pub const fn decode_xyz(buf: [u8; 6]) -> [i16; 3] {
    [
        i16::from_le_bytes([buf[0], buf[1]]),
        i16::from_le_bytes([buf[2], buf[3]]),
        i16::from_le_bytes([buf[4], buf[5]]),
    ]
}

/// Converts a raw left-justified signed 16-bit acceleration count to signed milli-g (`mg`) using
/// exact pure-32-bit arithmetic right shift and multiplication (DS10175 Table 4).
///
/// Maximum magnitude: `2_048 * 12 = 24_576 mg`, well within `i32` with zero floating-point
/// operations and zero division.
pub const fn raw_to_mg(raw: i16, range: Range, mode: PowerMode) -> i32 {
    let shifted = (raw as i32) >> mode.accel_right_shift();
    shifted * range.mg_per_lsb(mode)
}

/// Converts raw left-justified `[x, y, z]` counts to an [`AccelSample`] in milli-g (`mg`).
pub const fn raw_xyz_to_sample(raw: [i16; 3], range: Range, mode: PowerMode) -> AccelSample {
    AccelSample::from_mg([
        raw_to_mg(raw[0], range, mode),
        raw_to_mg(raw[1], range, mode),
        raw_to_mg(raw[2], range, mode),
    ])
}

/// Converts a raw left-justified signed 16-bit temperature count (`OUT_TEMP_L..=OUT_TEMP_H`) to a
/// relative temperature delta in hundredths of a degree Celsius (`°C * 100`) using pure 32-bit
/// integer arithmetic (zero float, zero division).
///
/// Per DS10175 Section 3.7:
/// - `Normal` / `HighRes`: 10-bit left-justified (`(raw >> 6) * 25`, `0.25 °C/LSB`, range
///   `-12_800..=12_775`).
/// - `LowPower`: 8-bit left-justified (`(raw >> 8) * 100`, `1 °C/LSB`, range `-12_800..=12_700`).
pub const fn raw_temp_to_delta_c_x100(raw: i16, mode: PowerMode) -> i16 {
    let delta = match mode {
        PowerMode::LowPower => ((raw as i32) >> 8) * 100,
        PowerMode::Normal | PowerMode::HighRes => ((raw as i32) >> 6) * 25,
    };
    delta as i16
}

/// Converts a raw left-justified signed 16-bit temperature count to nominal temperature in
/// hundredths of a degree Celsius (`2500 + delta`, nominal `+25.00 °C` offset per DS10175).
///
/// Result range is `-10_300..=15_275` (`-103.00 °C..=+152.75 °C`), fitting cleanly in `i16`.
pub const fn raw_temp_to_c_x100(raw: i16, mode: PowerMode) -> i16 {
    2_500 + raw_temp_to_delta_c_x100(raw, mode)
}

/// Generic STMicroelectronics LIS2DH12 3-axis I2C accelerometer and internal temperature sensor
/// driver.
#[derive(Debug)]
pub struct Lis2dh12<I> {
    bus: I,
    address: u8,
    range: Range,
    power_mode: PowerMode,
    odr: OutputDataRate,
    ctrl_reg1: u8,
    ctrl_reg2: u8,
    ctrl_reg3: u8,
    ctrl_reg4: u8,
    ctrl_reg5: u8,
    ctrl_reg6: u8,
    fifo_ctrl: u8,
    temp_cfg: u8,
}

impl<I> Lis2dh12<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` (`0x18` or `0x19`) with LIS2DH12 power-on
    /// shadow defaults (`CTRL_REG1 = 0x07`, `PowerDown`, `Normal`, `Range::G2`), without touching
    /// hardware yet.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` if `address` is neither [`DEFAULT_ADDRESS`]
    /// (`0x18`) nor [`ALT_ADDRESS`] (`0x19`).
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !is_valid_address(address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            range: Range::G2,
            power_mode: PowerMode::Normal,
            odr: OutputDataRate::PowerDown,
            ctrl_reg1: reg::CTRL1_XYZ_EN,
            ctrl_reg2: 0x00,
            ctrl_reg3: 0x00,
            ctrl_reg4: 0x00,
            ctrl_reg5: 0x00,
            ctrl_reg6: 0x00,
            fifo_ctrl: 0x00,
            temp_cfg: reg::TEMP_CFG_DISABLE,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x18`) with LIS2DH12 power-on shadow defaults.
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            range: Range::G2,
            power_mode: PowerMode::Normal,
            odr: OutputDataRate::PowerDown,
            ctrl_reg1: reg::CTRL1_XYZ_EN,
            ctrl_reg2: 0x00,
            ctrl_reg3: 0x00,
            ctrl_reg4: 0x00,
            ctrl_reg5: 0x00,
            ctrl_reg6: 0x00,
            fifo_ctrl: 0x00,
            temp_cfg: reg::TEMP_CFG_DISABLE,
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

    /// Returns the cached operating [`PowerMode`].
    pub const fn power_mode(&self) -> PowerMode {
        self.power_mode
    }

    /// Returns the cached [`OutputDataRate`].
    pub const fn odr(&self) -> OutputDataRate {
        self.odr
    }

    /// Returns `true` when the internal temperature sensor is cached as enabled.
    pub const fn temp_enabled(&self) -> bool {
        self.temp_cfg == reg::TEMP_CFG_ENABLE
    }

    /// Shadow of [`reg::CTRL_REG1`] (`0x20`).
    pub const fn ctrl_reg1_shadow(&self) -> u8 {
        self.ctrl_reg1
    }

    /// Shadow of [`reg::CTRL_REG2`] (`0x21`).
    pub const fn ctrl_reg2_shadow(&self) -> u8 {
        self.ctrl_reg2
    }

    /// Shadow of [`reg::CTRL_REG3`] (`0x22`).
    pub const fn ctrl_reg3_shadow(&self) -> u8 {
        self.ctrl_reg3
    }

    /// Shadow of [`reg::CTRL_REG4`] (`0x23`).
    pub const fn ctrl_reg4_shadow(&self) -> u8 {
        self.ctrl_reg4
    }

    /// Shadow of [`reg::CTRL_REG5`] (`0x24`).
    pub const fn ctrl_reg5_shadow(&self) -> u8 {
        self.ctrl_reg5
    }

    /// Shadow of [`reg::CTRL_REG6`] (`0x25`).
    pub const fn ctrl_reg6_shadow(&self) -> u8 {
        self.ctrl_reg6
    }

    /// Shadow of [`reg::FIFO_CTRL_REG`] (`0x2E`).
    pub const fn fifo_ctrl_shadow(&self) -> u8 {
        self.fifo_ctrl
    }

    /// Shadow of [`reg::TEMP_CFG_REG`] (`0x1F`).
    pub const fn temp_cfg_shadow(&self) -> u8 {
        self.temp_cfg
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

    const fn axes_shadow(&self) -> u8 {
        self.ctrl_reg1 & reg::CTRL1_XYZ_EN
    }

    const fn next_ctrl4_for_range(&self, range: Range) -> u8 {
        (self.ctrl_reg4 & !reg::CTRL4_FS_MASK) | range.bits()
    }

    const fn next_ctrl4_for_bdu(&self, enable: bool) -> u8 {
        if enable {
            self.ctrl_reg4 | reg::CTRL4_BDU
        } else {
            self.ctrl_reg4 & !reg::CTRL4_BDU
        }
    }

    const fn next_ctrl4_for_hr(&self, hr: bool) -> u8 {
        if hr {
            self.ctrl_reg4 | reg::CTRL4_HR
        } else {
            self.ctrl_reg4 & !reg::CTRL4_HR
        }
    }

    const fn next_ctrl4_for_self_test(&self, self_test: SelfTest) -> u8 {
        (self.ctrl_reg4 & !reg::CTRL4_ST_MASK) | (self_test as u8)
    }

    const fn next_ctrl1_for_lpen(&self, lpen: bool) -> u8 {
        if lpen {
            self.ctrl_reg1 | reg::CTRL1_LPEN
        } else {
            self.ctrl_reg1 & !reg::CTRL1_LPEN
        }
    }

    const fn next_ctrl5_for_fifo(&self, enable: bool) -> u8 {
        if enable {
            self.ctrl_reg5 | reg::CTRL5_FIFO_EN
        } else {
            self.ctrl_reg5 & !reg::CTRL5_FIFO_EN
        }
    }

    const fn next_ctrl5_for_latch(&self, channel: IntChannel, latched: bool) -> u8 {
        let bit = channel.lir_bit();
        if latched {
            self.ctrl_reg5 | bit
        } else {
            self.ctrl_reg5 & !bit
        }
    }

    const fn next_ctrl6_for_polarity(&self, active_low: bool) -> u8 {
        if active_low {
            self.ctrl_reg6 | reg::CTRL6_INT_POLARITY
        } else {
            self.ctrl_reg6 & !reg::CTRL6_INT_POLARITY
        }
    }
}

impl<I: I2c> Lis2dh12<I> {
    /// Reads [`reg::WHO_AM_I`] (`0x0F`).
    pub fn read_who_am_i(&mut self) -> Result<u8> {
        self.read_reg(reg::WHO_AM_I)
    }

    /// Reads [`reg::WHO_AM_I`] and verifies it equals [`WHO_AM_I`] (`0x33`).
    ///
    /// Returns `Err(Status::NO_DEVICE)` on ID mismatch.
    pub fn probe(&mut self) -> Result<u8> {
        let id = self.read_who_am_i()?;
        if id != WHO_AM_I {
            return Err(Status::NO_DEVICE);
        }
        Ok(id)
    }

    /// Validates `config`, probes `WHO_AM_I` (`0x33`), places the sensor in power-down with
    /// `LPen = 0` so `CTRL_REG4.HR` can transition safely without ever entering the forbidden
    /// `LPen = 1, HR = 1` state, configures `CTRL_REG4`, `CTRL_REG5`, `FIFO_CTRL_REG`, and
    /// `TEMP_CFG_REG`, and finally writes `CTRL_REG1` with the requested ODR, mode, and axes.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `config` pairs
    /// [`OutputDataRate::LowPowerHz1620`] with a non-low-power mode, sets invalid `axes` bits, or
    /// sets `fifo.watermark > 31`. Returns `Err(Status::NO_DEVICE)` on ID mismatch without writing
    /// any configuration register. Shadow registers are updated only after each bus write succeeds.
    pub fn init(&mut self, config: AccelConfig) -> Result<()> {
        let ctrl1 = config.odr.encode_ctrl1(config.mode, config.axes)?;
        let fifo_ctrl = config.fifo.encode()?;
        let ctrl4 = config.encode_ctrl4();
        let ctrl5 = if config.fifo.mode.enables_fifo() {
            reg::CTRL5_FIFO_EN
        } else {
            0x00
        };
        let temp_cfg = config.encode_temp_cfg();

        let _ = self.probe()?;

        // Power down with LPen = 0 before touching CTRL_REG4.HR.
        self.write_reg(reg::CTRL_REG1, config.axes)?;
        self.ctrl_reg1 = config.axes;
        self.odr = OutputDataRate::PowerDown;
        if self.power_mode == PowerMode::LowPower {
            self.power_mode = PowerMode::Normal;
        }

        self.write_reg(reg::CTRL_REG4, ctrl4)?;
        self.ctrl_reg4 = ctrl4;
        self.range = config.range;
        self.power_mode = match config.mode {
            PowerMode::HighRes => PowerMode::HighRes,
            PowerMode::Normal | PowerMode::LowPower => PowerMode::Normal,
        };

        self.write_reg(reg::CTRL_REG5, ctrl5)?;
        self.ctrl_reg5 = ctrl5;

        self.write_reg(reg::FIFO_CTRL_REG, fifo_ctrl)?;
        self.fifo_ctrl = fifo_ctrl;

        self.write_reg(reg::TEMP_CFG_REG, temp_cfg)?;
        self.temp_cfg = temp_cfg;

        self.write_reg(reg::CTRL_REG1, ctrl1)?;
        self.ctrl_reg1 = ctrl1;
        self.odr = config.odr;
        self.power_mode = config.mode;
        Ok(())
    }

    /// Sets full-scale [`Range`] (`CTRL_REG4.FS[5:4]`), preserving `BDU`, `HR`, and `ST`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_range(&mut self, range: Range) -> Result<()> {
        let next = self.next_ctrl4_for_range(range);
        self.write_reg(reg::CTRL_REG4, next)?;
        self.ctrl_reg4 = next;
        self.range = range;
        Ok(())
    }

    /// Sets operating [`PowerMode`] (`CTRL_REG1.LPen` and `CTRL_REG4.HR`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if the cached ODR is
    /// [`OutputDataRate::LowPowerHz1620`] and `mode != PowerMode::LowPower`. Transitions between
    /// `LowPower` and `HighRes` always step through `Normal` (`LPen = 0, HR = 0`) so hardware
    /// never sees the disallowed `LPen = 1, HR = 1` state. Shadow registers update only after each
    /// bus write succeeds.
    pub fn set_power_mode(&mut self, mode: PowerMode) -> Result<()> {
        if !self.odr.is_valid_for_mode(mode) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let next_ctrl1 = self.next_ctrl1_for_lpen(mode == PowerMode::LowPower);
        let next_ctrl4 = self.next_ctrl4_for_hr(mode == PowerMode::HighRes);

        match (self.power_mode, mode) {
            (PowerMode::LowPower, PowerMode::HighRes) => {
                self.write_reg(reg::CTRL_REG1, next_ctrl1)?;
                self.ctrl_reg1 = next_ctrl1;
                self.power_mode = PowerMode::Normal;
                self.write_reg(reg::CTRL_REG4, next_ctrl4)?;
                self.ctrl_reg4 = next_ctrl4;
                self.power_mode = PowerMode::HighRes;
            }
            (PowerMode::HighRes, PowerMode::LowPower) => {
                self.write_reg(reg::CTRL_REG4, next_ctrl4)?;
                self.ctrl_reg4 = next_ctrl4;
                self.power_mode = PowerMode::Normal;
                self.write_reg(reg::CTRL_REG1, next_ctrl1)?;
                self.ctrl_reg1 = next_ctrl1;
                self.power_mode = PowerMode::LowPower;
            }
            _ => {
                if next_ctrl1 != self.ctrl_reg1 {
                    self.write_reg(reg::CTRL_REG1, next_ctrl1)?;
                    self.ctrl_reg1 = next_ctrl1;
                }
                if next_ctrl4 != self.ctrl_reg4 {
                    self.write_reg(reg::CTRL_REG4, next_ctrl4)?;
                    self.ctrl_reg4 = next_ctrl4;
                }
                self.power_mode = mode;
            }
        }
        Ok(())
    }

    /// Sets [`OutputDataRate`] (`CTRL_REG1.ODR[7:4]`), preserving `LPen` and enabled axes.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if
    /// [`OutputDataRate::LowPowerHz1620`] is requested while `power_mode() != PowerMode::LowPower`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_odr(&mut self, odr: OutputDataRate) -> Result<()> {
        let next = odr.encode_ctrl1(self.power_mode, self.axes_shadow())?;
        self.write_reg(reg::CTRL_REG1, next)?;
        self.ctrl_reg1 = next;
        self.odr = odr;
        Ok(())
    }

    /// Enables or disables individual X/Y/Z axes (`CTRL_REG1[2:0]`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `axes` sets any bit
    /// outside [`reg::CTRL1_XYZ_EN`]. Leaves shadow state unchanged on bus error.
    pub fn set_axes(&mut self, axes: u8) -> Result<()> {
        let next = self.odr.encode_ctrl1(self.power_mode, axes)?;
        self.write_reg(reg::CTRL_REG1, next)?;
        self.ctrl_reg1 = next;
        Ok(())
    }

    /// Places the sensor in power-down mode (`ODR = PowerDown`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_power_down(&mut self) -> Result<()> {
        self.set_odr(OutputDataRate::PowerDown)
    }

    /// Enables or disables Block Data Update (`CTRL_REG4.BDU`, bit 7).
    ///
    /// Per DS10175 Section 3.7, `BDU = 1` is required for coherent multi-byte and temperature
    /// reads. Leaves shadow state unchanged on bus error.
    pub fn set_bdu(&mut self, enable: bool) -> Result<()> {
        let next = self.next_ctrl4_for_bdu(enable);
        self.write_reg(reg::CTRL_REG4, next)?;
        self.ctrl_reg4 = next;
        Ok(())
    }

    /// Configures electrostatic self-test mode (`CTRL_REG4.ST[2:1]`).
    /// Leaves shadow state unchanged on bus error.
    pub fn set_self_test(&mut self, self_test: SelfTest) -> Result<()> {
        let next = self.next_ctrl4_for_self_test(self_test);
        self.write_reg(reg::CTRL_REG4, next)?;
        self.ctrl_reg4 = next;
        Ok(())
    }

    /// Disconnects (`true`) or connects (`false`) the internal pull-up on the `SDO/SA0` pin
    /// (`CTRL_REG0.SDO_PU_DISC`), preserving mandatory bit 4 (`0x10`) per DS10175 Table 24.
    pub fn set_sdo_pullup_disconnected(&mut self, disconnect: bool) -> Result<()> {
        let value = if disconnect {
            reg::CTRL0_SDO_PU_DISC | reg::CTRL0_REQUIRED
        } else {
            reg::CTRL0_REQUIRED
        };
        self.write_reg(reg::CTRL_REG0, value)
    }

    /// Triggers internal memory reboot (`CTRL_REG5.BOOT = 1`, self-clearing bit).
    pub fn reboot_memory(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL_REG5, self.ctrl_reg5 | reg::CTRL5_BOOT)
    }

    /// Configures the internal high-pass filter (`CTRL_REG2`, `0x21`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` without touching the bus if `cfg.cutoff > 3`.
    /// Leaves shadow state unchanged on bus error.
    pub fn set_high_pass(&mut self, cfg: HighPassConfig) -> Result<()> {
        let next = cfg.encode()?;
        self.write_reg(reg::CTRL_REG2, next)?;
        self.ctrl_reg2 = next;
        Ok(())
    }

    /// Reads [`reg::REFERENCE`] (`0x26`), which also resets the high-pass filter in
    /// [`HighPassMode::NormalReset`].
    pub fn read_reference(&mut self) -> Result<u8> {
        self.read_reg(reg::REFERENCE)
    }

    /// Writes [`reg::REFERENCE`] (`0x26`).
    pub fn set_reference(&mut self, value: u8) -> Result<()> {
        self.write_reg(reg::REFERENCE, value)
    }

    /// Configures the 32-level hardware FIFO (`FIFO_CTRL_REG` and `CTRL_REG5.FIFO_EN`).
    ///
    /// Automatically enables `CTRL_REG5.FIFO_EN` when `cfg.mode != FifoMode::Bypass` and clears
    /// it when `cfg.mode == FifoMode::Bypass`, preserving interrupt latch bits in `CTRL_REG5`.
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `cfg.watermark > 31`.
    /// Shadow registers update only after each bus write succeeds.
    pub fn set_fifo_config(&mut self, cfg: FifoConfig) -> Result<()> {
        let next_fifo = cfg.encode()?;
        let enable_fifo = cfg.mode.enables_fifo();
        let next_ctrl5 = self.next_ctrl5_for_fifo(enable_fifo);

        if enable_fifo {
            if next_ctrl5 != self.ctrl_reg5 {
                self.write_reg(reg::CTRL_REG5, next_ctrl5)?;
                self.ctrl_reg5 = next_ctrl5;
            }
            self.write_reg(reg::FIFO_CTRL_REG, next_fifo)?;
            self.fifo_ctrl = next_fifo;
        } else {
            self.write_reg(reg::FIFO_CTRL_REG, next_fifo)?;
            self.fifo_ctrl = next_fifo;
            if next_ctrl5 != self.ctrl_reg5 {
                self.write_reg(reg::CTRL_REG5, next_ctrl5)?;
                self.ctrl_reg5 = next_ctrl5;
            }
        }
        Ok(())
    }

    /// Reads [`reg::FIFO_SRC_REG`] (`0x2F`) and decodes watermark, overrun, empty, and entry count.
    pub fn read_fifo_status(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(self.read_reg(reg::FIFO_SRC_REG)?))
    }

    /// Drains up to `out.len().min(32)` buffered samples from the hardware FIFO into `out`
    /// without allocating, returning the number of samples written.
    ///
    /// Each sample is read as a coherent 6-byte auto-increment burst starting at
    /// `reg::OUT_X_L | AUTO_INC_BIT` (`0xA8`).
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

    /// Configures inertial/threshold interrupt generator [`IntChannel::Int1`] or
    /// [`IntChannel::Int2`], updating `CTRL_REG5.LIR_INTx` and writing `INTx_THS`,
    /// `INTx_DURATION`, and `INTx_CFG`.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `cfg.threshold > 127`
    /// or `cfg.duration > 127`. Leaves `ctrl_reg5` shadow unchanged if its write fails.
    pub fn configure_interrupt(&mut self, channel: IntChannel, cfg: InterruptConfig) -> Result<()> {
        cfg.validate()?;
        let next_ctrl5 = self.next_ctrl5_for_latch(channel, cfg.latched);
        if next_ctrl5 != self.ctrl_reg5 {
            self.write_reg(reg::CTRL_REG5, next_ctrl5)?;
            self.ctrl_reg5 = next_ctrl5;
        }
        self.write_reg(channel.ths_reg(), cfg.threshold)?;
        self.write_reg(channel.dur_reg(), cfg.duration)?;
        self.write_reg(channel.cfg_reg(), cfg.cfg)
    }

    /// Writes `INT1` pin routing mask to [`reg::CTRL_REG3`] (`0x22`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if reserved bits (bits 3
    /// or 0) are set. Leaves shadow state unchanged on bus error.
    pub fn set_int1_pin_routing(&mut self, mask: u8) -> Result<()> {
        if (mask & !reg::CTRL3_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::CTRL_REG3, mask)?;
        self.ctrl_reg3 = mask;
        Ok(())
    }

    /// Writes `INT2` pin routing and polarity mask to [`reg::CTRL_REG6`] (`0x25`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if reserved bits (bits 2
    /// or 0) are set. Leaves shadow state unchanged on bus error.
    pub fn set_int2_pin_routing(&mut self, mask: u8) -> Result<()> {
        if (mask & !reg::CTRL6_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::CTRL_REG6, mask)?;
        self.ctrl_reg6 = mask;
        Ok(())
    }

    /// Sets global `INT1`/`INT2` pin polarity (`CTRL_REG6.INT_POLARITY`: `true` = active-low,
    /// `false` = active-high), preserving `INT2` routing bits. Leaves shadow state unchanged on
    /// bus error.
    pub fn set_int_polarity(&mut self, active_low: bool) -> Result<()> {
        let next = self.next_ctrl6_for_polarity(active_low);
        self.write_reg(reg::CTRL_REG6, next)?;
        self.ctrl_reg6 = next;
        Ok(())
    }

    /// Reads (and clears if latched) [`reg::INT1_SRC`] or [`reg::INT2_SRC`].
    pub fn read_int_source(&mut self, channel: IntChannel) -> Result<IntSource> {
        Ok(IntSource(self.read_reg(channel.src_reg())?))
    }

    /// Configures single- and double-click detection (`CLICK_THS`, `TIME_LIMIT`, `TIME_LATENCY`,
    /// `TIME_WINDOW`, `CLICK_CFG`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `cfg.cfg` sets reserved
    /// bits `7:6`, `cfg.threshold > 127`, or `cfg.time_limit > 127`.
    pub fn configure_click(&mut self, cfg: ClickConfig) -> Result<()> {
        let click_ths = cfg.encode_click_ths()?;
        self.write_reg(reg::CLICK_THS, click_ths)?;
        self.write_reg(reg::TIME_LIMIT, cfg.time_limit)?;
        self.write_reg(reg::TIME_LATENCY, cfg.time_latency)?;
        self.write_reg(reg::TIME_WINDOW, cfg.time_window)?;
        self.write_reg(reg::CLICK_CFG, cfg.cfg)
    }

    /// Reads (and clears if latched) [`reg::CLICK_SRC`] (`0x39`).
    pub fn read_click_source(&mut self) -> Result<ClickSource> {
        Ok(ClickSource(self.read_reg(reg::CLICK_SRC)?))
    }

    /// Configures sleep-to-wake and return-to-sleep thresholds (`ACT_THS`, `ACT_DUR`).
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` before touching the bus if `threshold > 127`.
    pub fn set_activity_wake(&mut self, threshold: u8, duration: u8) -> Result<()> {
        if threshold > reg::SEVEN_BIT_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg(reg::ACT_THS, threshold)?;
        self.write_reg(reg::ACT_DUR, duration)
    }

    /// Enables (`0xC0`) or disables (`0x00`) the internal temperature sensor in
    /// [`reg::TEMP_CFG_REG`] (`0x1F`).
    ///
    /// When enabling, automatically sets `CTRL_REG4.BDU = 1` first if not already set (required by
    /// DS10175 Section 3.7 for temperature readout). Shadow registers update only after each bus
    /// write succeeds.
    pub fn set_temp_enabled(&mut self, enable: bool) -> Result<()> {
        if enable && (self.ctrl_reg4 & reg::CTRL4_BDU) == 0 {
            let next_ctrl4 = self.next_ctrl4_for_bdu(true);
            self.write_reg(reg::CTRL_REG4, next_ctrl4)?;
            self.ctrl_reg4 = next_ctrl4;
        }
        let next_temp = if enable {
            reg::TEMP_CFG_ENABLE
        } else {
            reg::TEMP_CFG_DISABLE
        };
        self.write_reg(reg::TEMP_CFG_REG, next_temp)?;
        self.temp_cfg = next_temp;
        Ok(())
    }

    /// Reads auxiliary temperature status flags ([`reg::STATUS_REG_AUX`], `0x07`).
    pub fn read_aux_status(&mut self) -> Result<AuxStatus> {
        Ok(AuxStatus(self.read_reg(reg::STATUS_REG_AUX)?))
    }

    /// Returns `true` when [`reg::STATUS_REG_AUX`] reports new temperature data (`TDA`).
    pub fn temp_data_ready(&mut self) -> Result<bool> {
        Ok(self.read_aux_status()?.temp_data_ready())
    }

    /// Reads the raw signed 16-bit left-justified temperature register pair via a 2-byte
    /// auto-increment burst starting at `reg::OUT_TEMP_L | AUTO_INC_BIT` (`0x8C`).
    pub fn read_temp_raw(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_auto_inc(reg::OUT_TEMP_L, &mut buf)?;
        Ok(i16::from_le_bytes(buf))
    }

    /// Reads the internal temperature delta in hundredths of a degree Celsius (`°C * 100`) using
    /// the cached [`PowerMode`] (`0.25 °C/LSB` in Normal/HighRes, `1 °C/LSB` in LowPower).
    pub fn read_temp_delta_c_x100(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_delta_c_x100(raw, self.power_mode))
    }

    /// Reads the nominal internal temperature in hundredths of a degree Celsius (`2500 + delta`,
    /// nominal `+25.00 °C` offset per DS10175) using the cached [`PowerMode`].
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw()?;
        Ok(raw_temp_to_c_x100(raw, self.power_mode))
    }

    /// Reads acceleration data status flags ([`reg::STATUS_REG`], `0x27`).
    pub fn read_status(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg(reg::STATUS_REG)?))
    }

    /// Returns `true` when [`reg::STATUS_REG`] reports new X-, Y-, and Z-axis data (`ZYXDA`).
    pub fn data_ready(&mut self) -> Result<bool> {
        Ok(self.read_status()?.zyx_data_ready())
    }

    /// Reads one coherent 6-byte `OUT_X_L..=OUT_Z_H` auto-increment burst (`0xA8`) as raw signed
    /// 16-bit left-justified `[x, y, z]` counts.
    pub fn read_raw(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst_auto_inc(reg::OUT_X_L, &mut buf)?;
        Ok(decode_xyz(buf))
    }

    /// Reads one coherent 3-axis acceleration sample in signed milli-g (`mg`) using the cached
    /// [`Range`] and [`PowerMode`].
    pub fn read_accel_fixed(&mut self) -> Result<AccelSample> {
        let raw = self.read_raw()?;
        Ok(raw_xyz_to_sample(raw, self.range, self.power_mode))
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

    fn read_burst_auto_inc(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start | AUTO_INC_BIT], buf)
            .map_err(i2c_status)
    }
}

impl<I: I2c> Accelerometer for Lis2dh12<I> {
    fn read_accel_fixed(&mut self) -> Result<AccelSample> {
        Lis2dh12::read_accel_fixed(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Lis2dh12<I> {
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
    pub async fn init_async(&mut self, config: AccelConfig) -> Result<()> {
        let ctrl1 = config.odr.encode_ctrl1(config.mode, config.axes)?;
        let fifo_ctrl = config.fifo.encode()?;
        let ctrl4 = config.encode_ctrl4();
        let ctrl5 = if config.fifo.mode.enables_fifo() {
            reg::CTRL5_FIFO_EN
        } else {
            0x00
        };
        let temp_cfg = config.encode_temp_cfg();

        let _ = self.probe_async().await?;

        self.write_reg_async(reg::CTRL_REG1, config.axes).await?;
        self.ctrl_reg1 = config.axes;
        self.odr = OutputDataRate::PowerDown;
        if self.power_mode == PowerMode::LowPower {
            self.power_mode = PowerMode::Normal;
        }

        self.write_reg_async(reg::CTRL_REG4, ctrl4).await?;
        self.ctrl_reg4 = ctrl4;
        self.range = config.range;
        self.power_mode = match config.mode {
            PowerMode::HighRes => PowerMode::HighRes,
            PowerMode::Normal | PowerMode::LowPower => PowerMode::Normal,
        };

        self.write_reg_async(reg::CTRL_REG5, ctrl5).await?;
        self.ctrl_reg5 = ctrl5;

        self.write_reg_async(reg::FIFO_CTRL_REG, fifo_ctrl).await?;
        self.fifo_ctrl = fifo_ctrl;

        self.write_reg_async(reg::TEMP_CFG_REG, temp_cfg).await?;
        self.temp_cfg = temp_cfg;

        self.write_reg_async(reg::CTRL_REG1, ctrl1).await?;
        self.ctrl_reg1 = ctrl1;
        self.odr = config.odr;
        self.power_mode = config.mode;
        Ok(())
    }

    /// Async twin of [`set_range`](Self::set_range).
    pub async fn set_range_async(&mut self, range: Range) -> Result<()> {
        let next = self.next_ctrl4_for_range(range);
        self.write_reg_async(reg::CTRL_REG4, next).await?;
        self.ctrl_reg4 = next;
        self.range = range;
        Ok(())
    }

    /// Async twin of [`set_power_mode`](Self::set_power_mode).
    pub async fn set_power_mode_async(&mut self, mode: PowerMode) -> Result<()> {
        if !self.odr.is_valid_for_mode(mode) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let next_ctrl1 = self.next_ctrl1_for_lpen(mode == PowerMode::LowPower);
        let next_ctrl4 = self.next_ctrl4_for_hr(mode == PowerMode::HighRes);

        match (self.power_mode, mode) {
            (PowerMode::LowPower, PowerMode::HighRes) => {
                self.write_reg_async(reg::CTRL_REG1, next_ctrl1).await?;
                self.ctrl_reg1 = next_ctrl1;
                self.power_mode = PowerMode::Normal;
                self.write_reg_async(reg::CTRL_REG4, next_ctrl4).await?;
                self.ctrl_reg4 = next_ctrl4;
                self.power_mode = PowerMode::HighRes;
            }
            (PowerMode::HighRes, PowerMode::LowPower) => {
                self.write_reg_async(reg::CTRL_REG4, next_ctrl4).await?;
                self.ctrl_reg4 = next_ctrl4;
                self.power_mode = PowerMode::Normal;
                self.write_reg_async(reg::CTRL_REG1, next_ctrl1).await?;
                self.ctrl_reg1 = next_ctrl1;
                self.power_mode = PowerMode::LowPower;
            }
            _ => {
                if next_ctrl1 != self.ctrl_reg1 {
                    self.write_reg_async(reg::CTRL_REG1, next_ctrl1).await?;
                    self.ctrl_reg1 = next_ctrl1;
                }
                if next_ctrl4 != self.ctrl_reg4 {
                    self.write_reg_async(reg::CTRL_REG4, next_ctrl4).await?;
                    self.ctrl_reg4 = next_ctrl4;
                }
                self.power_mode = mode;
            }
        }
        Ok(())
    }

    /// Async twin of [`set_odr`](Self::set_odr).
    pub async fn set_odr_async(&mut self, odr: OutputDataRate) -> Result<()> {
        let next = odr.encode_ctrl1(self.power_mode, self.axes_shadow())?;
        self.write_reg_async(reg::CTRL_REG1, next).await?;
        self.ctrl_reg1 = next;
        self.odr = odr;
        Ok(())
    }

    /// Async twin of [`set_axes`](Self::set_axes).
    pub async fn set_axes_async(&mut self, axes: u8) -> Result<()> {
        let next = self.odr.encode_ctrl1(self.power_mode, axes)?;
        self.write_reg_async(reg::CTRL_REG1, next).await?;
        self.ctrl_reg1 = next;
        Ok(())
    }

    /// Async twin of [`set_power_down`](Self::set_power_down).
    pub async fn set_power_down_async(&mut self) -> Result<()> {
        self.set_odr_async(OutputDataRate::PowerDown).await
    }

    /// Async twin of [`set_bdu`](Self::set_bdu).
    pub async fn set_bdu_async(&mut self, enable: bool) -> Result<()> {
        let next = self.next_ctrl4_for_bdu(enable);
        self.write_reg_async(reg::CTRL_REG4, next).await?;
        self.ctrl_reg4 = next;
        Ok(())
    }

    /// Async twin of [`set_self_test`](Self::set_self_test).
    pub async fn set_self_test_async(&mut self, self_test: SelfTest) -> Result<()> {
        let next = self.next_ctrl4_for_self_test(self_test);
        self.write_reg_async(reg::CTRL_REG4, next).await?;
        self.ctrl_reg4 = next;
        Ok(())
    }

    /// Async twin of [`set_sdo_pullup_disconnected`](Self::set_sdo_pullup_disconnected).
    pub async fn set_sdo_pullup_disconnected_async(&mut self, disconnect: bool) -> Result<()> {
        let value = if disconnect {
            reg::CTRL0_SDO_PU_DISC | reg::CTRL0_REQUIRED
        } else {
            reg::CTRL0_REQUIRED
        };
        self.write_reg_async(reg::CTRL_REG0, value).await
    }

    /// Async twin of [`reboot_memory`](Self::reboot_memory).
    pub async fn reboot_memory_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL_REG5, self.ctrl_reg5 | reg::CTRL5_BOOT)
            .await
    }

    /// Async twin of [`set_high_pass`](Self::set_high_pass).
    pub async fn set_high_pass_async(&mut self, cfg: HighPassConfig) -> Result<()> {
        let next = cfg.encode()?;
        self.write_reg_async(reg::CTRL_REG2, next).await?;
        self.ctrl_reg2 = next;
        Ok(())
    }

    /// Async twin of [`read_reference`](Self::read_reference).
    pub async fn read_reference_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::REFERENCE).await
    }

    /// Async twin of [`set_reference`](Self::set_reference).
    pub async fn set_reference_async(&mut self, value: u8) -> Result<()> {
        self.write_reg_async(reg::REFERENCE, value).await
    }

    /// Async twin of [`set_fifo_config`](Self::set_fifo_config).
    pub async fn set_fifo_config_async(&mut self, cfg: FifoConfig) -> Result<()> {
        let next_fifo = cfg.encode()?;
        let enable_fifo = cfg.mode.enables_fifo();
        let next_ctrl5 = self.next_ctrl5_for_fifo(enable_fifo);

        if enable_fifo {
            if next_ctrl5 != self.ctrl_reg5 {
                self.write_reg_async(reg::CTRL_REG5, next_ctrl5).await?;
                self.ctrl_reg5 = next_ctrl5;
            }
            self.write_reg_async(reg::FIFO_CTRL_REG, next_fifo).await?;
            self.fifo_ctrl = next_fifo;
        } else {
            self.write_reg_async(reg::FIFO_CTRL_REG, next_fifo).await?;
            self.fifo_ctrl = next_fifo;
            if next_ctrl5 != self.ctrl_reg5 {
                self.write_reg_async(reg::CTRL_REG5, next_ctrl5).await?;
                self.ctrl_reg5 = next_ctrl5;
            }
        }
        Ok(())
    }

    /// Async twin of [`read_fifo_status`](Self::read_fifo_status).
    pub async fn read_fifo_status_async(&mut self) -> Result<FifoStatus> {
        Ok(FifoStatus::from_raw(
            self.read_reg_async(reg::FIFO_SRC_REG).await?,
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

    /// Async twin of [`configure_interrupt`](Self::configure_interrupt).
    pub async fn configure_interrupt_async(
        &mut self,
        channel: IntChannel,
        cfg: InterruptConfig,
    ) -> Result<()> {
        cfg.validate()?;
        let next_ctrl5 = self.next_ctrl5_for_latch(channel, cfg.latched);
        if next_ctrl5 != self.ctrl_reg5 {
            self.write_reg_async(reg::CTRL_REG5, next_ctrl5).await?;
            self.ctrl_reg5 = next_ctrl5;
        }
        self.write_reg_async(channel.ths_reg(), cfg.threshold)
            .await?;
        self.write_reg_async(channel.dur_reg(), cfg.duration)
            .await?;
        self.write_reg_async(channel.cfg_reg(), cfg.cfg).await
    }

    /// Async twin of [`set_int1_pin_routing`](Self::set_int1_pin_routing).
    pub async fn set_int1_pin_routing_async(&mut self, mask: u8) -> Result<()> {
        if (mask & !reg::CTRL3_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::CTRL_REG3, mask).await?;
        self.ctrl_reg3 = mask;
        Ok(())
    }

    /// Async twin of [`set_int2_pin_routing`](Self::set_int2_pin_routing).
    pub async fn set_int2_pin_routing_async(&mut self, mask: u8) -> Result<()> {
        if (mask & !reg::CTRL6_MASK) != 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::CTRL_REG6, mask).await?;
        self.ctrl_reg6 = mask;
        Ok(())
    }

    /// Async twin of [`set_int_polarity`](Self::set_int_polarity).
    pub async fn set_int_polarity_async(&mut self, active_low: bool) -> Result<()> {
        let next = self.next_ctrl6_for_polarity(active_low);
        self.write_reg_async(reg::CTRL_REG6, next).await?;
        self.ctrl_reg6 = next;
        Ok(())
    }

    /// Async twin of [`read_int_source`](Self::read_int_source).
    pub async fn read_int_source_async(&mut self, channel: IntChannel) -> Result<IntSource> {
        Ok(IntSource(self.read_reg_async(channel.src_reg()).await?))
    }

    /// Async twin of [`configure_click`](Self::configure_click).
    pub async fn configure_click_async(&mut self, cfg: ClickConfig) -> Result<()> {
        let click_ths = cfg.encode_click_ths()?;
        self.write_reg_async(reg::CLICK_THS, click_ths).await?;
        self.write_reg_async(reg::TIME_LIMIT, cfg.time_limit)
            .await?;
        self.write_reg_async(reg::TIME_LATENCY, cfg.time_latency)
            .await?;
        self.write_reg_async(reg::TIME_WINDOW, cfg.time_window)
            .await?;
        self.write_reg_async(reg::CLICK_CFG, cfg.cfg).await
    }

    /// Async twin of [`read_click_source`](Self::read_click_source).
    pub async fn read_click_source_async(&mut self) -> Result<ClickSource> {
        Ok(ClickSource(self.read_reg_async(reg::CLICK_SRC).await?))
    }

    /// Async twin of [`set_activity_wake`](Self::set_activity_wake).
    pub async fn set_activity_wake_async(&mut self, threshold: u8, duration: u8) -> Result<()> {
        if threshold > reg::SEVEN_BIT_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.write_reg_async(reg::ACT_THS, threshold).await?;
        self.write_reg_async(reg::ACT_DUR, duration).await
    }

    /// Async twin of [`set_temp_enabled`](Self::set_temp_enabled).
    pub async fn set_temp_enabled_async(&mut self, enable: bool) -> Result<()> {
        if enable && (self.ctrl_reg4 & reg::CTRL4_BDU) == 0 {
            let next_ctrl4 = self.next_ctrl4_for_bdu(true);
            self.write_reg_async(reg::CTRL_REG4, next_ctrl4).await?;
            self.ctrl_reg4 = next_ctrl4;
        }
        let next_temp = if enable {
            reg::TEMP_CFG_ENABLE
        } else {
            reg::TEMP_CFG_DISABLE
        };
        self.write_reg_async(reg::TEMP_CFG_REG, next_temp).await?;
        self.temp_cfg = next_temp;
        Ok(())
    }

    /// Async twin of [`read_aux_status`](Self::read_aux_status).
    pub async fn read_aux_status_async(&mut self) -> Result<AuxStatus> {
        Ok(AuxStatus(self.read_reg_async(reg::STATUS_REG_AUX).await?))
    }

    /// Async twin of [`temp_data_ready`](Self::temp_data_ready).
    pub async fn temp_data_ready_async(&mut self) -> Result<bool> {
        Ok(self.read_aux_status_async().await?.temp_data_ready())
    }

    /// Async twin of [`read_temp_raw`](Self::read_temp_raw).
    pub async fn read_temp_raw_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_auto_inc_async(reg::OUT_TEMP_L, &mut buf)
            .await?;
        Ok(i16::from_le_bytes(buf))
    }

    /// Async twin of [`read_temp_delta_c_x100`](Self::read_temp_delta_c_x100).
    pub async fn read_temp_delta_c_x100_async(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw_async().await?;
        Ok(raw_temp_to_delta_c_x100(raw, self.power_mode))
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let raw = self.read_temp_raw_async().await?;
        Ok(raw_temp_to_c_x100(raw, self.power_mode))
    }

    /// Async twin of [`read_status`](Self::read_status).
    pub async fn read_status_async(&mut self) -> Result<StatusFlags> {
        Ok(StatusFlags(self.read_reg_async(reg::STATUS_REG).await?))
    }

    /// Async twin of [`data_ready`](Self::data_ready).
    pub async fn data_ready_async(&mut self) -> Result<bool> {
        Ok(self.read_status_async().await?.zyx_data_ready())
    }

    /// Async twin of [`read_raw`](Self::read_raw).
    pub async fn read_raw_async(&mut self) -> Result<[i16; 3]> {
        let mut buf = [0u8; 6];
        self.read_burst_auto_inc_async(reg::OUT_X_L, &mut buf)
            .await?;
        Ok(decode_xyz(buf))
    }

    /// Async twin of [`read_accel_fixed`](Self::read_accel_fixed).
    pub async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
        let raw = self.read_raw_async().await?;
        Ok(raw_xyz_to_sample(raw, self.range, self.power_mode))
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

    async fn read_burst_auto_inc_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start | AUTO_INC_BIT], buf)
            .await
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncAccelerometer for Lis2dh12<I> {
    async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
        Lis2dh12::read_accel_fixed_async(self).await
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
        assert_eq!(DEFAULT_ADDRESS, 0x18);
        assert_eq!(ALT_ADDRESS, 0x19);
        assert_eq!(WHO_AM_I, 0x33);
        for bad in [0x00u8, 0x17, 0x1A, 0x53, 0x68, 0x77, 0xFF] {
            assert!(!is_valid_address(bad));
        }
    }

    #[test]
    fn sensitivity_and_scaling_match_ds10175_table_4() {
        // HighRes (12-bit, >> 4): 1 / 2 / 4 / 12 mg/LSB.
        assert_eq!(Range::G2.mg_per_lsb(PowerMode::HighRes), 1);
        assert_eq!(Range::G4.mg_per_lsb(PowerMode::HighRes), 2);
        assert_eq!(Range::G8.mg_per_lsb(PowerMode::HighRes), 4);
        assert_eq!(Range::G16.mg_per_lsb(PowerMode::HighRes), 12);

        // Normal (10-bit, >> 6): 4 / 8 / 16 / 48 mg/LSB.
        assert_eq!(Range::G2.mg_per_lsb(PowerMode::Normal), 4);
        assert_eq!(Range::G4.mg_per_lsb(PowerMode::Normal), 8);
        assert_eq!(Range::G8.mg_per_lsb(PowerMode::Normal), 16);
        assert_eq!(Range::G16.mg_per_lsb(PowerMode::Normal), 48);

        // LowPower (8-bit, >> 8): 16 / 32 / 64 / 192 mg/LSB.
        assert_eq!(Range::G2.mg_per_lsb(PowerMode::LowPower), 16);
        assert_eq!(Range::G4.mg_per_lsb(PowerMode::LowPower), 32);
        assert_eq!(Range::G8.mg_per_lsb(PowerMode::LowPower), 64);
        assert_eq!(Range::G16.mg_per_lsb(PowerMode::LowPower), 192);

        // +1g and -1g left-justified counts across modes and ranges.
        assert_eq!(raw_to_mg(1_000 << 4, Range::G2, PowerMode::HighRes), 1_000);
        assert_eq!(
            raw_to_mg(-(1_000 << 4), Range::G2, PowerMode::HighRes),
            -1_000
        );
        assert_eq!(raw_to_mg(500 << 4, Range::G4, PowerMode::HighRes), 1_000);
        assert_eq!(raw_to_mg(250 << 4, Range::G8, PowerMode::HighRes), 1_000);
        assert_eq!(raw_to_mg(100 << 4, Range::G16, PowerMode::HighRes), 1_200);

        assert_eq!(raw_to_mg(250 << 6, Range::G2, PowerMode::Normal), 1_000);
        assert_eq!(raw_to_mg(-(125 << 6), Range::G4, PowerMode::Normal), -1_000);
        assert_eq!(raw_to_mg(64 << 6, Range::G8, PowerMode::Normal), 1_024);
        assert_eq!(raw_to_mg(25 << 6, Range::G16, PowerMode::Normal), 1_200);

        assert_eq!(raw_to_mg(64 << 8, Range::G2, PowerMode::LowPower), 1_024);
        assert_eq!(
            raw_to_mg(-(32 << 8), Range::G4, PowerMode::LowPower),
            -1_024
        );
        assert_eq!(raw_to_mg(16 << 8, Range::G8, PowerMode::LowPower), 1_024);
        assert_eq!(raw_to_mg(10 << 8, Range::G16, PowerMode::LowPower), 1_920);

        // Full-scale i16 extremes never overflow i32.
        assert_eq!(raw_to_mg(i16::MIN, Range::G16, PowerMode::HighRes), -24_576);
        assert_eq!(raw_to_mg(i16::MAX, Range::G16, PowerMode::HighRes), 24_564);
        assert_eq!(raw_to_mg(i16::MIN, Range::G16, PowerMode::Normal), -24_576);
        assert_eq!(raw_to_mg(i16::MAX, Range::G16, PowerMode::Normal), 24_528);
        assert_eq!(
            raw_to_mg(i16::MIN, Range::G16, PowerMode::LowPower),
            -24_576
        );
        assert_eq!(raw_to_mg(i16::MAX, Range::G16, PowerMode::LowPower), 24_384);
    }

    #[test]
    fn temp_scaling_matches_ds10175_section_3_7() {
        // Normal / HighRes: 10-bit left-justified, 0.25 °C/LSB (25 c°C/LSB).
        for mode in [PowerMode::Normal, PowerMode::HighRes] {
            assert_eq!(raw_temp_to_delta_c_x100(0, mode), 0);
            assert_eq!(raw_temp_to_c_x100(0, mode), 2_500);
            assert_eq!(raw_temp_to_delta_c_x100(1 << 6, mode), 25);
            assert_eq!(raw_temp_to_c_x100(1 << 6, mode), 2_525);
            assert_eq!(raw_temp_to_delta_c_x100(-(1 << 6), mode), -25);
            assert_eq!(raw_temp_to_c_x100(-(1 << 6), mode), 2_475);
            // -40.00 °C = -65.00 °C delta = -260 LSB; +85.00 °C = +60.00 °C delta = +240 LSB.
            assert_eq!(raw_temp_to_c_x100((-260) << 6, mode), -4_000);
            assert_eq!(raw_temp_to_c_x100(240 << 6, mode), 8_500);
            // Extremes fit cleanly in i16.
            assert_eq!(raw_temp_to_delta_c_x100(i16::MIN, mode), -12_800);
            assert_eq!(raw_temp_to_delta_c_x100(i16::MAX, mode), 12_775);
            assert_eq!(raw_temp_to_c_x100(i16::MIN, mode), -10_300);
            assert_eq!(raw_temp_to_c_x100(i16::MAX, mode), 15_275);
        }

        // LowPower: 8-bit left-justified, 1 °C/LSB (100 c°C/LSB).
        assert_eq!(raw_temp_to_delta_c_x100(0, PowerMode::LowPower), 0);
        assert_eq!(raw_temp_to_c_x100(0, PowerMode::LowPower), 2_500);
        assert_eq!(raw_temp_to_delta_c_x100(1 << 8, PowerMode::LowPower), 100);
        assert_eq!(raw_temp_to_c_x100(1 << 8, PowerMode::LowPower), 2_600);
        assert_eq!(
            raw_temp_to_delta_c_x100(-(1 << 8), PowerMode::LowPower),
            -100
        );
        assert_eq!(raw_temp_to_c_x100((-65) << 8, PowerMode::LowPower), -4_000);
        assert_eq!(raw_temp_to_c_x100(60 << 8, PowerMode::LowPower), 8_500);
        assert_eq!(
            raw_temp_to_delta_c_x100(i16::MIN, PowerMode::LowPower),
            -12_800
        );
        assert_eq!(
            raw_temp_to_delta_c_x100(i16::MAX, PowerMode::LowPower),
            12_700
        );
    }

    #[test]
    fn odr_and_register_encodings_match_ds10175() {
        let all = [
            (OutputDataRate::PowerDown, 0x00u8, true),
            (OutputDataRate::Hz1, 0x10, true),
            (OutputDataRate::Hz10, 0x20, true),
            (OutputDataRate::Hz25, 0x30, true),
            (OutputDataRate::Hz50, 0x40, true),
            (OutputDataRate::Hz100, 0x50, true),
            (OutputDataRate::Hz200, 0x60, true),
            (OutputDataRate::Hz400, 0x70, true),
            (OutputDataRate::LowPowerHz1620, 0x80, false),
            (OutputDataRate::Hz1344OrLp5376, 0x90, true),
        ];
        for (odr, shifted, non_lp_ok) in all {
            assert_eq!(
                odr.encode_ctrl1(PowerMode::LowPower, reg::CTRL1_XYZ_EN),
                Ok(shifted | reg::CTRL1_LPEN | reg::CTRL1_XYZ_EN)
            );
            for mode in [PowerMode::Normal, PowerMode::HighRes] {
                assert_eq!(odr.is_valid_for_mode(mode), non_lp_ok);
                if non_lp_ok {
                    assert_eq!(
                        odr.encode_ctrl1(mode, reg::CTRL1_XYZ_EN),
                        Ok(shifted | reg::CTRL1_XYZ_EN)
                    );
                } else {
                    assert_eq!(
                        odr.encode_ctrl1(mode, reg::CTRL1_XYZ_EN),
                        Err(Status::INVALID_ARGUMENT)
                    );
                }
            }
        }
        assert_eq!(
            OutputDataRate::Hz100.encode_ctrl1(PowerMode::HighRes, 0x08),
            Err(Status::INVALID_ARGUMENT)
        );

        let def = AccelConfig::default();
        assert_eq!(def.encode_ctrl4(), reg::CTRL4_BDU | reg::CTRL4_HR);
        assert_eq!(def.encode_temp_cfg(), 0x00);

        // temp_enable forces BDU = 1 even if bdu = false.
        let temp_cfg = AccelConfig {
            range: Range::G8,
            mode: PowerMode::Normal,
            bdu: false,
            temp_enable: true,
            ..AccelConfig::default()
        };
        assert_eq!(temp_cfg.encode_ctrl4(), reg::CTRL4_BDU | (Range::G8 as u8));
        assert_eq!(temp_cfg.encode_temp_cfg(), reg::TEMP_CFG_ENABLE);

        // FIFO encoding & status decoding.
        assert_eq!(
            FifoConfig {
                mode: FifoMode::StreamToFifo,
                trigger_int2: true,
                watermark: 31,
            }
            .encode(),
            Ok(0xFF)
        );
        assert_eq!(
            FifoConfig {
                mode: FifoMode::Stream,
                trigger_int2: false,
                watermark: 32,
            }
            .encode(),
            Err(Status::INVALID_ARGUMENT)
        );

        assert_eq!(
            FifoStatus::from_raw(reg::FIFO_SRC_EMPTY),
            FifoStatus {
                watermark: false,
                overrun: false,
                empty: true,
                entries: 0,
            }
        );
        assert_eq!(
            FifoStatus::from_raw(reg::FIFO_SRC_WTM | 18),
            FifoStatus {
                watermark: true,
                overrun: false,
                empty: false,
                entries: 18,
            }
        );
        assert_eq!(
            FifoStatus::from_raw(reg::FIFO_SRC_WTM | reg::FIFO_SRC_OVRN | 31),
            FifoStatus {
                watermark: true,
                overrun: true,
                empty: false,
                entries: 32,
            }
        );

        // High-pass filter encoding.
        assert_eq!(
            HighPassConfig {
                mode: HighPassMode::Autoreset,
                cutoff: 3,
                fds: true,
                hp_click: true,
                hp_ia2: true,
                hp_ia1: true,
            }
            .encode(),
            Ok(0xFF)
        );
        assert_eq!(
            HighPassConfig {
                cutoff: 4,
                ..HighPassConfig::default()
            }
            .encode(),
            Err(Status::INVALID_ARGUMENT)
        );

        // Status / source decoders.
        let st = StatusFlags(0xFF);
        assert_eq!(st.raw(), 0xFF);
        assert!(st.zyx_overrun() && st.z_overrun() && st.y_overrun() && st.x_overrun());
        assert!(st.zyx_data_ready() && st.z_data_ready() && st.y_data_ready() && st.x_data_ready());

        let aux = AuxStatus(reg::AUX_TOR | reg::AUX_TDA);
        assert_eq!(aux.raw(), reg::AUX_TOR | reg::AUX_TDA);
        assert!(aux.temp_overrun() && aux.temp_data_ready());

        let isrc = IntSource(0x7F);
        assert_eq!(isrc.raw(), 0x7F);
        assert!(isrc.active() && isrc.z_high() && isrc.z_low());
        assert!(isrc.y_high() && isrc.y_low() && isrc.x_high() && isrc.x_low());

        let csrc = ClickSource(0x7F);
        assert_eq!(csrc.raw(), 0x7F);
        assert!(csrc.active() && csrc.double_click() && csrc.single_click() && csrc.negative());
        assert!(csrc.z() && csrc.y() && csrc.x());
    }

    #[test]
    fn decodes_le_burst_and_builds_sample() {
        let mut buf = [0u8; 6];
        buf[0..2].copy_from_slice(&(1_000i16 << 4).to_le_bytes());
        buf[2..4].copy_from_slice(&(-(500i16 << 4)).to_le_bytes());
        buf[4..6].copy_from_slice(&(250i16 << 4).to_le_bytes());
        let raw = decode_xyz(buf);
        assert_eq!(raw, [16_000, -8_000, 4_000]);
        assert_eq!(
            raw_xyz_to_sample(raw, Range::G2, PowerMode::HighRes),
            AccelSample::from_mg([1_000, -500, 250])
        );
        assert_eq!(
            raw_xyz_to_sample(raw, Range::G4, PowerMode::Normal),
            AccelSample::from_mg([2_000, -1_000, 496])
        );
    }
}
