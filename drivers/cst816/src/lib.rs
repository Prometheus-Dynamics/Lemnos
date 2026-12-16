//! Generic, board-agnostic Hynitron CST816S / CST816T / CST816D / CST820 capacitive touch
//! controller driver over I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the controller's I2C registers over `embedded-hal` (and
//! `embedded-hal-async` under `feature = "async"`). Reset / interrupt GPIOs and display-coordinate
//! rotation stay in the board crate. It implements [`TouchController`] and
//! [`AsyncTouchController`] with zero heap allocation.
//!
//! Register addresses (`0x01..=0x06`, `0xA7..=0xA9`, `0xE5`, `0xFA`, `0xFE`), default 7-bit I2C
//! address (`0x15`), chip IDs (`0xB4` CST816S, `0xB5` CST816T, `0xB6` CST816D, `0xB7` CST820),
//! gesture codes, and 12-bit coordinate packing follow the Hynitron CST816S/D/T register
//! documentation and open-source embedded CST816 drivers.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_touch::AsyncTouchController;
pub use lemnos_contract_touch::{TouchController, TouchEvent, TouchReport, TouchSample};
pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C address of Hynitron CST816S / CST816T / CST816D / CST820 controllers (`0x15`).
pub const DEFAULT_ADDRESS: u8 = 0x15;

/// Expected `CHIP_ID` (`0xA7`) for CST816S.
pub const CHIP_ID_CST816S: u8 = 0xB4;
/// Expected `CHIP_ID` (`0xA7`) for CST816T.
pub const CHIP_ID_CST816T: u8 = 0xB5;
/// Expected `CHIP_ID` (`0xA7`) for CST816D.
pub const CHIP_ID_CST816D: u8 = 0xB6;
/// Expected `CHIP_ID` (`0xA7`) for CST820.
pub const CHIP_ID_CST820: u8 = 0xB7;

/// Sleep-mode command written to `SLEEP_MODE` (`0xE5`).
const CMD_DEEP_SLEEP: u8 = 0x03;

/// Hynitron CST816S / CST816D / CST816T / CST820 8-bit register map.
pub mod reg {
    /// Hardware gesture ID (`0x00` none, `0x01..=0x05`, `0x0B`, `0x0C`).
    pub const GESTURE_ID: u8 = 0x01;
    /// Active finger count (`0` or `1`).
    pub const FINGER_NUM: u8 = 0x02;
    /// Touch event flag (`[7:6]`) and X coordinate high nibble (`[3:0]`).
    pub const XPOS_H: u8 = 0x03;
    /// X coordinate low byte (`[7:0]`).
    pub const XPOS_L: u8 = 0x04;
    /// Touch ID (`[7:4]`) and Y coordinate high nibble (`[3:0]`).
    pub const YPOS_H: u8 = 0x05;
    /// Y coordinate low byte (`[7:0]`).
    pub const YPOS_L: u8 = 0x06;
    /// Chip variant identifier (`0xB4` CST816S, `0xB5` CST816T, `0xB6` CST816D, `0xB7` CST820).
    pub const CHIP_ID: u8 = 0xA7;
    /// Project / glass identifier.
    pub const PROJ_ID: u8 = 0xA8;
    /// Firmware revision byte.
    pub const FW_VERSION: u8 = 0xA9;
    /// Deep-sleep command register (`0x03` enters sleep).
    pub const SLEEP_MODE: u8 = 0xE5;
    /// Interrupt pin behaviour control register.
    pub const IRQ_CTL: u8 = 0xFA;
    /// Disable automatic low-power sleep (`0x00` = auto-sleep enabled, `0x01` = stay awake).
    pub const DIS_AUTO_SLEEP: u8 = 0xFE;
}

/// Identified Hynitron CST816-family chip variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChipVariant {
    /// CST816S (`0xB4`).
    Cst816s,
    /// CST816T (`0xB5`).
    Cst816t,
    /// CST816D (`0xB6`).
    Cst816d,
    /// CST820 (`0xB7`).
    Cst820,
}

impl ChipVariant {
    /// Decodes a `CHIP_ID` (`0xA7`) byte into a known CST816-family variant.
    pub const fn from_chip_id(id: u8) -> Option<Self> {
        match id {
            CHIP_ID_CST816S => Some(Self::Cst816s),
            CHIP_ID_CST816T => Some(Self::Cst816t),
            CHIP_ID_CST816D => Some(Self::Cst816d),
            CHIP_ID_CST820 => Some(Self::Cst820),
            _ => None,
        }
    }
}

/// Controller identification read from `0xA7..=0xA9`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChipInfo {
    /// Raw `CHIP_ID` byte (`0xA7`).
    pub chip_id: u8,
    /// Decoded variant, if recognized.
    pub variant: Option<ChipVariant>,
    /// Project / panel ID (`0xA8`).
    pub project_id: u8,
    /// Firmware version (`0xA9`).
    pub fw_version: u8,
}

/// Hardware-detected gesture reported in `GESTURE_ID` (`0x01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Gesture {
    /// No gesture detected (`0x00`).
    #[default]
    None,
    /// Swipe up (`0x01`).
    SlideUp,
    /// Swipe down (`0x02`).
    SlideDown,
    /// Swipe left (`0x03`).
    SlideLeft,
    /// Swipe right (`0x04`).
    SlideRight,
    /// Single tap (`0x05`).
    SingleClick,
    /// Double tap (`0x0B`).
    DoubleClick,
    /// Long press (`0x0C`).
    LongPress,
    /// Vendor-specific or unrecognized gesture code.
    Unknown(u8),
}

impl Gesture {
    /// Decodes a `GESTURE_ID` (`0x01`) byte.
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            0x00 => Self::None,
            0x01 => Self::SlideUp,
            0x02 => Self::SlideDown,
            0x03 => Self::SlideLeft,
            0x04 => Self::SlideRight,
            0x05 => Self::SingleClick,
            0x0B => Self::DoubleClick,
            0x0C => Self::LongPress,
            other => Self::Unknown(other),
        }
    }
}

/// One decoded 6-byte CST816 touch frame (`0x01..=0x06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchFrame {
    /// Hardware-detected gesture (`0x01`).
    pub gesture: Gesture,
    /// Reported finger count (`0x02`).
    pub finger_count: u8,
    /// Active touch sample when `finger_count > 0` (`None` when released).
    pub point: Option<TouchSample>,
}

impl TouchFrame {
    /// Decodes the 6-byte burst read from `GESTURE_ID` (`0x01..=0x06`).
    pub const fn from_bytes(buf: [u8; 6]) -> Self {
        let gesture = Gesture::from_raw(buf[0]);
        let finger_count = buf[1];
        let event = match buf[2] >> 6 {
            0 => TouchEvent::Down,
            1 => TouchEvent::Up,
            2 => TouchEvent::Contact,
            _ => TouchEvent::Unknown,
        };
        let x = (((buf[2] & 0x0F) as u16) << 8) | (buf[3] as u16);
        let id = (buf[4] >> 4) & 0x0F;
        let y = (((buf[4] & 0x0F) as u16) << 8) | (buf[5] as u16);

        let point = if finger_count > 0 {
            Some(TouchSample {
                id,
                event,
                x,
                y,
                size: 0,
            })
        } else {
            None
        };
        Self {
            gesture,
            finger_count,
            point,
        }
    }

    /// Converts this frame into a contract-level [`TouchReport`].
    pub const fn to_report(self) -> TouchReport {
        let mut report = TouchReport::empty();
        if let Some(sample) = self.point {
            report.push(sample);
        }
        report
    }
}

/// Generic Hynitron CST816S / CST816T / CST816D / CST820 capacitive touch controller driver.
#[derive(Debug)]
pub struct Cst816<I> {
    bus: I,
    address: u8,
}

impl<I> Cst816<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x15`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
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

impl<I: I2c> Cst816<I> {
    /// Reads `CHIP_ID`, `PROJ_ID`, and `FW_VERSION` (`0xA7..=0xA9`) in one 3-byte burst.
    pub fn read_chip_info(&mut self) -> Result<ChipInfo> {
        let mut buf = [0u8; 3];
        self.read_burst(reg::CHIP_ID, &mut buf)?;
        Ok(ChipInfo {
            chip_id: buf[0],
            variant: ChipVariant::from_chip_id(buf[0]),
            project_id: buf[1],
            fw_version: buf[2],
        })
    }

    /// Non-destructively verifies that `CHIP_ID` (`0xA7`) matches a known CST816/CST820 variant.
    /// Returns `NO_DEVICE` if the ID is unrecognized.
    pub fn probe(&mut self) -> Result<ChipInfo> {
        let info = self.read_chip_info()?;
        if info.variant.is_none() {
            return Err(Status::NO_DEVICE);
        }
        Ok(info)
    }

    /// Enables (`true` -> `0x00`) or disables (`false` -> `0x01`) automatic low-power sleep in
    /// `DIS_AUTO_SLEEP` (`0xFE`). Disabling auto-sleep keeps the controller responsive to I2C
    /// polling even without active touches.
    pub fn set_auto_sleep(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled { 0x00 } else { 0x01 };
        self.write_reg(reg::DIS_AUTO_SLEEP, val)
    }

    /// Commands the controller into deep sleep (`SLEEP_MODE` `0xE5 = 0x03`). Wake requires a
    /// hardware reset pulse on the board's RST pin.
    pub fn enter_sleep(&mut self) -> Result<()> {
        self.write_reg(reg::SLEEP_MODE, CMD_DEEP_SLEEP)
    }

    /// Writes `IRQ_CTL` (`0xFA`) interrupt-pulse configuration bits.
    pub fn set_irq_control(&mut self, value: u8) -> Result<()> {
        self.write_reg(reg::IRQ_CTL, value)
    }

    /// Reads one 6-byte touch frame (`0x01..=0x06`: gesture, finger count, event, ID, X, Y).
    pub fn read_frame(&mut self) -> Result<TouchFrame> {
        let mut buf = [0u8; 6];
        self.read_burst(reg::GESTURE_ID, &mut buf)?;
        Ok(TouchFrame::from_bytes(buf))
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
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

impl<I: I2c> TouchController for Cst816<I> {
    fn max_points(&self) -> usize {
        1
    }

    fn poll_touch(&mut self) -> Result<Option<TouchReport>> {
        let frame = self.read_frame()?;
        Ok(Some(frame.to_report()))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Cst816<I> {
    /// Async twin of [`read_chip_info`](Self::read_chip_info).
    pub async fn read_chip_info_async(&mut self) -> Result<ChipInfo> {
        let mut buf = [0u8; 3];
        self.read_burst_async(reg::CHIP_ID, &mut buf).await?;
        Ok(ChipInfo {
            chip_id: buf[0],
            variant: ChipVariant::from_chip_id(buf[0]),
            project_id: buf[1],
            fw_version: buf[2],
        })
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<ChipInfo> {
        let info = self.read_chip_info_async().await?;
        if info.variant.is_none() {
            return Err(Status::NO_DEVICE);
        }
        Ok(info)
    }

    /// Async twin of [`set_auto_sleep`](Self::set_auto_sleep).
    pub async fn set_auto_sleep_async(&mut self, enabled: bool) -> Result<()> {
        let val = if enabled { 0x00 } else { 0x01 };
        self.write_reg_async(reg::DIS_AUTO_SLEEP, val).await
    }

    /// Async twin of [`enter_sleep`](Self::enter_sleep).
    pub async fn enter_sleep_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::SLEEP_MODE, CMD_DEEP_SLEEP).await
    }

    /// Async twin of [`set_irq_control`](Self::set_irq_control).
    pub async fn set_irq_control_async(&mut self, value: u8) -> Result<()> {
        self.write_reg_async(reg::IRQ_CTL, value).await
    }

    /// Async twin of [`read_frame`](Self::read_frame).
    pub async fn read_frame_async(&mut self) -> Result<TouchFrame> {
        let mut buf = [0u8; 6];
        self.read_burst_async(reg::GESTURE_ID, &mut buf).await?;
        Ok(TouchFrame::from_bytes(buf))
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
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
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTouchController for Cst816<I> {
    fn max_points(&self) -> usize {
        1
    }

    async fn poll_touch_async(&mut self) -> Result<Option<TouchReport>> {
        let frame = self.read_frame_async().await?;
        Ok(Some(frame.to_report()))
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_gestures_events_and_12bit_coordinates() {
        // Gesture = SingleClick (0x05), finger_count = 1, Contact (0b10 << 6 = 0x80) | X=0x123,
        // ID = 2 (0x20) | Y=0x0AB.
        let frame = TouchFrame::from_bytes([0x05, 0x01, 0x81, 0x23, 0x20, 0xAB]);
        assert_eq!(frame.gesture, Gesture::SingleClick);
        assert_eq!(frame.finger_count, 1);
        assert_eq!(
            frame.point,
            Some(TouchSample {
                id: 2,
                event: TouchEvent::Contact,
                x: 0x123,
                y: 0x0AB,
                size: 0,
            })
        );

        let report = frame.to_report();
        assert_eq!(report.len(), 1);
        assert_eq!(report.points()[0], frame.point.unwrap());

        // Released frame (finger_count = 0) yields empty report while preserving gesture.
        let released = TouchFrame::from_bytes([0x01, 0x00, 0x40, 0x00, 0x00, 0x00]);
        assert_eq!(released.gesture, Gesture::SlideUp);
        assert!(released.point.is_none());
        assert!(released.to_report().is_empty());
    }
}
