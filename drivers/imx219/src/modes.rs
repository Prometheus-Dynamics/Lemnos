//! Verified Sony IMX219 2-lane MIPI-CSI common initialization sequence and mode geometry.
//!
//! Transcribed from upstream Linux kernel v6.12 (`drivers/media/i2c/imx219.c`, `imx219_common_regs`
//! and `supported_modes`), with the mainline symmetrical-binning fix so `1920x1080` uses unbinned
//! 1:1 cropping instead of asymmetric vertical binning.

use crate::reg;

/// A single 8-bit register write `(register_address, value)`.
pub(crate) type RegVal = (u16, u8);

/// Common 2-lane initialization sequence (24 MHz external clock, 182.4 MHz pixel rate, 456 MHz
/// MIPI CSI-2 link frequency, 3448 pixel line length).
///
/// 16-bit big-endian registers (`PLL_VT_MPY`, `PLL_OP_MPY`, `LINE_LENGTH_A`, `EXCK_FREQ`) are
/// expanded into explicit high/low byte pairs matching Linux v6.12 `imx219_common_regs`.
pub(crate) const COMMON_REGS_2LANE: &[RegVal] = &[
    // Enter software standby before configuring PLL and analog blocks.
    (reg::MODE_SELECT, 0x00),
    // Manufacturer unlock sequence for extended register bank 0x3000..=0x5FFF.
    (0x30EB, 0x05),
    (0x30EB, 0x0C),
    (0x300A, 0xFF),
    (0x300B, 0xFF),
    (0x30EB, 0x05),
    (0x30EB, 0x09),
    // 2-lane PLL clock table (24 MHz XCLK -> 182.4 MHz pixel clock, 456 MHz link clock).
    (reg::VTPXCK_DIV, 5),
    (reg::VTSYCK_DIV, 1),
    (reg::PREPLLCK_VT_DIV, 3),
    (reg::PREPLLCK_OP_DIV, 3),
    (reg::PLL_VT_MPY_H, 0x00),
    (reg::PLL_VT_MPY_L, 57),
    (reg::OPSYCK_DIV, 1),
    (reg::PLL_OP_MPY_H, 0x00),
    (reg::PLL_OP_MPY_L, 114),
    // Sensor analog/timing initialization values (Linux v6.12 imx219_common_regs).
    (0x455E, 0x00),
    (0x471E, 0x4B),
    (0x4767, 0x0F),
    (0x4750, 0x14),
    (0x4540, 0x00),
    (0x47B4, 0x14),
    (0x4713, 0x30),
    (0x478B, 0x10),
    (0x478F, 0x10),
    (0x4793, 0x10),
    (0x4797, 0x0E),
    (0x479B, 0x0E),
    // Frame bank group A defaults: LINE_LENGTH_A = 3448 (0x0D78), odd inc = 1.
    (reg::LINE_LENGTH_A_H, 0x0D),
    (reg::LINE_LENGTH_A_L, 0x78),
    (reg::X_ODD_INC_A, 1),
    (reg::Y_ODD_INC_A, 1),
    // Auto MIPI D-PHY timing and 24 MHz external clock (24 * 256 = 0x1800).
    (reg::DPHY_CTRL, 0x00),
    (reg::EXCK_FREQ_H, 0x18),
    (reg::EXCK_FREQ_L, 0x00),
    // 2-lane MIPI CSI-2 link.
    (reg::CSI_LANE_MODE, 0x01),
];

/// Active-array crop rectangle and binning flag for a mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropWindow {
    /// Start X in active pixel array (`X_ADD_STA_A`).
    pub x_start: u16,
    /// End X inclusive in active pixel array (`X_ADD_END_A`).
    pub x_end: u16,
    /// Start Y in active pixel array (`Y_ADD_STA_A`).
    pub y_start: u16,
    /// End Y inclusive in active pixel array (`Y_ADD_END_A`).
    pub y_end: u16,
    /// Whether 2x2 binning is active (`true` -> 2x2 binned, `false` -> 1:1 unbinned).
    pub binned_2x2: bool,
}
