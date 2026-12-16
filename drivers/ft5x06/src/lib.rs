//! Generic, board-agnostic FocalTech FT5x06 (5-point) and FT6x36 (2-point) capacitive touch
//! controller driver over I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the controller over an embedded-hal 1.0 [`I2c`] bus (and optional
//! `embedded-hal-async` under `feature = "async"`). Reset/interrupt GPIO handling, I2C pull-ups,
//! and display-coordinate rotation belong to the board crate.
//!
//! Register addresses (`0x01` gesture ID, `0x02` `TD_STATUS`, `0x03..=0x20` 6-byte contact
//! records, `0x80` threshold, `0xA1..=0xA8` library/chip/firmware/vendor identity block), 12-bit
//! big-endian X/Y packing, 4-bit touch IDs, and 2-bit event flags (`Down`, `Up`, `Contact`)
//! follow the FocalTech FT5x06 / FT6x36 datasheets and upstream Linux kernel v6.12
//! (`drivers/input/touchscreen/edt-ft5x06.c`).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_touch::AsyncTouchController;
pub use lemnos_contract_touch::{TouchController, TouchSample};
pub use lemnos_core::{Result, Status};

/// Default 7-bit I2C address of FocalTech FT5x06 / FT6x36 controllers.
pub const DEFAULT_ADDRESS: u8 = 0x38;

/// Maximum simultaneous touch contacts reported by FT6x36-class controllers (FT6206/FT6236/FT6336).
pub const FT6X36_MAX_POINTS: usize = 2;

/// Maximum simultaneous touch contacts reported by FT5x06-class controllers.
pub const FT5X06_MAX_POINTS: usize = 5;

/// Maximum simultaneous touch contacts supported in [`TouchReport`] (zero allocation).
pub const MAX_POINTS: usize = FT5X06_MAX_POINTS;

/// Common FocalTech vendor identifier byte in [`reg::VENDOR_ID`] (`0xA8`).
pub const VENDOR_ID_FOCALTECH: u8 = 0x11;

/// Bytes per touch contact record starting at [`reg::TOUCH1_XH`] (`0x03`).
const POINT_BYTES: usize = 6;

/// Header bytes before the first touch record when burst-reading from [`reg::GEST_ID`] (`0x01`):
/// `[GEST_ID, TD_STATUS]`.
const HEADER_BYTES: usize = 2;

/// FocalTech FT5x06 / FT6x36 8-bit register addresses (FocalTech FT5x06 / FT6x36 datasheets).
pub mod reg {
    /// Operating mode (`0x00` = normal working mode, `0x40` = factory test mode).
    pub const DEV_MODE: u8 = 0x00;
    /// Decoded gesture identifier (`0x00` = none).
    pub const GEST_ID: u8 = 0x01;
    /// Number of active touch points in bits `[3:0]`.
    pub const TD_STATUS: u8 = 0x02;
    /// Start of the 6-byte touch contact records (`0x03..=0x20` for up to 5 contacts).
    pub const TOUCH1_XH: u8 = 0x03;
    /// Touch detection threshold (`ID_G_THGROUP`).
    pub const TH_GROUP: u8 = 0x80;
    /// Power control (`0x00` = stay active, `0x01` = auto-switch to monitor mode).
    pub const CTRL: u8 = 0x86;
    /// Active-mode report period (`ID_G_PERIODACTIVE`).
    pub const PERIOD_ACTIVE: u8 = 0x88;
    /// Monitor-mode report period (`ID_G_PERIODMONITOR`).
    pub const PERIOD_MONITOR: u8 = 0x89;
    /// Library version high byte (`ID_G_LIB_VERSION_H`).
    pub const LIB_VERSION_H: u8 = 0xA1;
    /// Library version low byte (`ID_G_LIB_VERSION_L`).
    pub const LIB_VERSION_L: u8 = 0xA2;
    /// Chip identifier / cipher (`ID_G_CIPHER`: e.g. `0x06` FT6206, `0x36` FT6236, `0x55` FT5x06,
    /// `0x64` FT6336U).
    pub const CHIP_ID: u8 = 0xA3;
    /// Interrupt pin output mode (`0x00` = polling, `0x01` = trigger).
    pub const G_MODE: u8 = 0xA4;
    /// Current power mode (`0x00` = active, `0x01` = monitor, `0x03` = hibernate).
    pub const PWR_MODE: u8 = 0xA5;
    /// Application firmware version (`ID_G_FIRMID`).
    pub const FIRMID: u8 = 0xA6;
    /// FocalTech / panel vendor identifier (`ID_G_FOCALTECH_ID`, commonly `0x11`).
    pub const VENDOR_ID: u8 = 0xA8;
}

/// Touch contact lifecycle event flag encoded in bits `[7:6]` of `TOUCHn_XH`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum TouchEvent {
    /// Finger just touched the panel (`0b00`, Put Down).
    Down = 0,
    /// Finger just lifted from the panel (`0b01`, Put Up).
    Up = 1,
    /// Finger remains in contact (`0b10`, Contact / Move).
    Contact = 2,
    /// No valid event (`0b11`, Reserved).
    #[default]
    Reserved = 3,
}

impl TouchEvent {
    /// Decodes the 2-bit event flag from bits `[7:6]` of a `TOUCHn_XH` register byte.
    pub const fn from_xh(xh: u8) -> Self {
        match (xh >> 6) & 0x03 {
            0 => Self::Down,
            1 => Self::Up,
            2 => Self::Contact,
            _ => Self::Reserved,
        }
    }
}

/// FocalTech controller family inferred from [`reg::CHIP_ID`] (`0xA3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChipFamily {
    /// FT5x06-class 5-point controller (`0x54`, `0x55`, `0x58`).
    Ft5x06,
    /// FT6x36-class 2-point controller (`0x06` FT6206, `0x36` FT6236, `0x64` FT6336U/FT6236U).
    Ft6x36,
    /// Other valid FocalTech-compatible chip ID byte (defaults to 5-point capacity).
    Other(u8),
}

impl ChipFamily {
    /// Infers the family from the [`reg::CHIP_ID`] (`0xA3`) byte.
    pub const fn from_chip_id(chip_id: u8) -> Self {
        match chip_id {
            0x06 | 0x36 | 0x64 => Self::Ft6x36,
            0x54 | 0x55 | 0x58 => Self::Ft5x06,
            other => Self::Other(other),
        }
    }

    /// Maximum simultaneous touch contacts reported by this family.
    pub const fn max_points(self) -> usize {
        match self {
            Self::Ft6x36 => FT6X36_MAX_POINTS,
            Self::Ft5x06 | Self::Other(_) => FT5X06_MAX_POINTS,
        }
    }
}

/// Interrupt pin behaviour programmed in [`reg::G_MODE`] (`0xA4`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum InterruptMode {
    /// Polling mode (`0x00`): INT stays low while touch is active.
    Polling = 0x00,
    /// Trigger mode (`0x01`): INT pulses on touch events.
    Trigger = 0x01,
}

/// Controller identity block read from `0xA1..=0xA8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeviceInfo {
    /// Chip identifier / cipher (`0xA3`).
    pub chip_id: u8,
    /// Vendor / panel identifier (`0xA8`).
    pub vendor_id: u8,
    /// Firmware version (`0xA6`).
    pub firmware_version: u8,
    /// Library version (`0xA1..=0xA2`, big-endian).
    pub library_version: u16,
}

impl DeviceInfo {
    /// Controller family inferred from `chip_id`.
    pub const fn family(&self) -> ChipFamily {
        ChipFamily::from_chip_id(self.chip_id)
    }

    /// Whether `vendor_id` equals the standard FocalTech ID (`0x11`).
    pub const fn is_focaltech_vendor(&self) -> bool {
        self.vendor_id == VENDOR_ID_FOCALTECH
    }

    /// Whether the identity block looks like a live controller rather than a floating/dead bus
    /// (`0x00` or `0xFF` on chip or vendor ID).
    pub const fn is_present(&self) -> bool {
        self.chip_id != 0x00
            && self.chip_id != 0xFF
            && self.vendor_id != 0x00
            && self.vendor_id != 0xFF
    }
}

/// One touch contact decoded from a 6-byte FocalTech contact record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchPoint {
    /// 4-bit hardware touch tracking identifier (`0..=15`).
    pub id: u8,
    /// Lifecycle event flag (`Down`, `Up`, `Contact`, `Reserved`).
    pub event: TouchEvent,
    /// 12-bit X coordinate (`0..=4095`).
    pub x: u16,
    /// 12-bit Y coordinate (`0..=4095`).
    pub y: u16,
    /// Touch pressure / weight byte (`0` on controllers that omit weight).
    pub weight: u8,
    /// 4-bit touch area (`misc >> 4`, `0` on controllers that omit area).
    pub area: u8,
}

impl TouchPoint {
    /// Decodes a 6-byte FocalTech touch record `[xh, xl, yh, yl, weight, misc]`.
    pub const fn decode(raw: [u8; POINT_BYTES]) -> Self {
        let event = TouchEvent::from_xh(raw[0]);
        let x = ((raw[0] as u16 & 0x0F) << 8) | raw[1] as u16;
        let id = raw[2] >> 4;
        let y = ((raw[2] as u16 & 0x0F) << 8) | raw[3] as u16;
        let weight = raw[4];
        let area = raw[5] >> 4;
        Self {
            id,
            event,
            x,
            y,
            weight,
            area,
        }
    }
}

/// Fixed-capacity snapshot of up to [`MAX_POINTS`] simultaneous touch contacts (zero allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchReport {
    /// Gesture identifier from [`reg::GEST_ID`] (`0x00` when none).
    pub gesture: u8,
    /// Number of valid entries in `points` (`0..=5`).
    pub count: u8,
    points: [TouchPoint; MAX_POINTS],
}

impl TouchReport {
    /// The valid touch contacts in this report (`0..=5`).
    pub fn points(&self) -> &[TouchPoint] {
        &self.points[..usize::from(self.count).min(MAX_POINTS)]
    }

    /// Whether no touch contacts are active (`count == 0`).
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Generic FocalTech FT5x06 / FT6x36 capacitive touch controller driver over I2C.
#[derive(Debug)]
pub struct Ft5x06<I> {
    bus: I,
    address: u8,
    max_points: u8,
    family: Option<ChipFamily>,
}

impl<I> Ft5x06<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` (typically [`DEFAULT_ADDRESS`] `0x38`)
    /// without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            max_points: MAX_POINTS as u8,
            family: None,
        })
    }

    /// Restricts the maximum simultaneous contacts polled (`1..=5`, e.g. `2` for FT6x36).
    ///
    /// Returns `INVALID_ARGUMENT` if `max_points` is `0` or exceeds [`MAX_POINTS`].
    pub fn with_max_points(mut self, max_points: usize) -> Result<Self> {
        if max_points == 0 || max_points > MAX_POINTS {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.max_points = max_points as u8;
        Ok(self)
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Maximum simultaneous touch points accepted by [`poll`](Self::poll).
    pub const fn max_points(&self) -> usize {
        self.max_points as usize
    }

    /// The detected controller family, if [`probe`](Self::probe) has run.
    pub const fn family(&self) -> Option<ChipFamily> {
        self.family
    }

    /// The underlying I2C bus.
    pub fn bus(&self) -> &I {
        &self.bus
    }

    /// The underlying I2C bus, mutably.
    pub fn bus_mut(&mut self) -> &mut I {
        &mut self.bus
    }

    /// Gives the I2C bus back.
    pub fn release(self) -> I {
        self.bus
    }

    fn decode_info(raw: [u8; 8]) -> DeviceInfo {
        // Burst starting at 0xA1: [0xA1 LIB_H, 0xA2 LIB_L, 0xA3 CHIP_ID, 0xA4 G_MODE,
        //                          0xA5 PWR_MODE, 0xA6 FIRMID, 0xA7 rsvd, 0xA8 VENDOR_ID]
        DeviceInfo {
            library_version: u16::from_be_bytes([raw[0], raw[1]]),
            chip_id: raw[2],
            firmware_version: raw[5],
            vendor_id: raw[7],
        }
    }

    fn apply_probe(&mut self, info: DeviceInfo) -> Result<DeviceInfo> {
        if !info.is_present() {
            return Err(Status::NO_DEVICE);
        }
        let family = info.family();
        self.family = Some(family);
        self.max_points = family.max_points() as u8;
        Ok(info)
    }

    fn decode_report(&self, raw: &[u8]) -> Result<TouchReport> {
        let gesture = raw[0];
        let count = raw[1] & 0x0F;
        let count_usize = usize::from(count);
        if count_usize > self.max_points() || count_usize > MAX_POINTS {
            return Err(Status::IO);
        }
        let mut points = [TouchPoint::default(); MAX_POINTS];
        let body = &raw[HEADER_BYTES..HEADER_BYTES + count_usize * POINT_BYTES];
        for (dst, chunk) in points[..count_usize]
            .iter_mut()
            .zip(body.as_chunks::<POINT_BYTES>().0)
        {
            *dst = TouchPoint::decode(*chunk);
        }
        Ok(TouchReport {
            gesture,
            count,
            points,
        })
    }
}

impl<I: I2c> Ft5x06<I> {
    /// Reads the identity block (`0xA1..=0xA8`: library version, chip ID, firmware version,
    /// vendor ID) in a single I2C burst without modifying any register.
    pub fn device_info(&mut self) -> Result<DeviceInfo> {
        let mut raw = [0u8; 8];
        self.read_burst(reg::LIB_VERSION_H, &mut raw)?;
        Ok(Self::decode_info(raw))
    }

    /// Probes the controller by reading `0xA1..=0xA8`, rejecting floating-bus `0x00`/`0xFF`
    /// chip or vendor IDs with `NO_DEVICE`, and configuring `max_points` for the detected family
    /// (`2` for FT6x36, `5` for FT5x06).
    pub fn probe(&mut self) -> Result<DeviceInfo> {
        let info = self.device_info()?;
        self.apply_probe(info)
    }

    /// Polls gesture, active contact count, and up to [`max_points`](Self::max_points) touch
    /// points in a single zero-allocation I2C burst starting at [`reg::GEST_ID`] (`0x01`).
    ///
    /// Returns `Err(Status::IO)` if the hardware reports more contacts than `max_points`.
    pub fn poll(&mut self) -> Result<TouchReport> {
        let mut raw = [0u8; HEADER_BYTES + MAX_POINTS * POINT_BYTES];
        let len = HEADER_BYTES + self.max_points() * POINT_BYTES;
        self.read_burst(reg::GEST_ID, &mut raw[..len])?;
        self.decode_report(&raw[..len])
    }

    /// Sets touch detection threshold (`ID_G_THGROUP`, `0x80`).
    pub fn set_threshold(&mut self, threshold: u8) -> Result<()> {
        self.write_reg(reg::TH_GROUP, threshold)
    }

    /// Sets interrupt pin behaviour (`ID_G_MODE`, `0xA4`).
    pub fn set_interrupt_mode(&mut self, mode: InterruptMode) -> Result<()> {
        self.write_reg(reg::G_MODE, mode as u8)
    }

    /// Sets active-mode scan period (`ID_G_PERIODACTIVE`, `0x88`).
    pub fn set_active_period(&mut self, period: u8) -> Result<()> {
        self.write_reg(reg::PERIOD_ACTIVE, period)
    }

    /// Reads one 8-bit register.
    pub fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.read_burst(register, &mut byte)?;
        Ok(byte[0])
    }

    /// Writes one 8-bit register.
    pub fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }

    fn read_burst(&mut self, start_reg: u8, out: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start_reg], out)
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ft5x06<I> {
    /// Async twin of [`device_info`](Self::device_info).
    pub async fn device_info_async(&mut self) -> Result<DeviceInfo> {
        let mut raw = [0u8; 8];
        self.read_burst_async(reg::LIB_VERSION_H, &mut raw).await?;
        Ok(Self::decode_info(raw))
    }

    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(&mut self) -> Result<DeviceInfo> {
        let info = self.device_info_async().await?;
        self.apply_probe(info)
    }

    /// Async twin of [`poll`](Self::poll).
    pub async fn poll_async(&mut self) -> Result<TouchReport> {
        let mut raw = [0u8; HEADER_BYTES + MAX_POINTS * POINT_BYTES];
        let len = HEADER_BYTES + self.max_points() * POINT_BYTES;
        self.read_burst_async(reg::GEST_ID, &mut raw[..len]).await?;
        self.decode_report(&raw[..len])
    }

    /// Async twin of [`set_threshold`](Self::set_threshold).
    pub async fn set_threshold_async(&mut self, threshold: u8) -> Result<()> {
        self.write_reg_async(reg::TH_GROUP, threshold).await
    }

    /// Async twin of [`set_interrupt_mode`](Self::set_interrupt_mode).
    pub async fn set_interrupt_mode_async(&mut self, mode: InterruptMode) -> Result<()> {
        self.write_reg_async(reg::G_MODE, mode as u8).await
    }

    /// Async twin of [`set_active_period`](Self::set_active_period).
    pub async fn set_active_period_async(&mut self, period: u8) -> Result<()> {
        self.write_reg_async(reg::PERIOD_ACTIVE, period).await
    }

    /// Async twin of [`read_reg`](Self::read_reg).
    pub async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut byte = [0u8; 1];
        self.read_burst_async(register, &mut byte).await?;
        Ok(byte[0])
    }

    /// Async twin of [`write_reg`](Self::write_reg).
    pub async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }

    async fn read_burst_async(&mut self, start_reg: u8, out: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start_reg], out)
            .await
            .map_err(i2c_status)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

fn to_contract_event(event: TouchEvent) -> lemnos_contract_touch::TouchEvent {
    match event {
        TouchEvent::Down => lemnos_contract_touch::TouchEvent::Down,
        TouchEvent::Up => lemnos_contract_touch::TouchEvent::Up,
        TouchEvent::Contact => lemnos_contract_touch::TouchEvent::Contact,
        TouchEvent::Reserved => lemnos_contract_touch::TouchEvent::Unknown,
    }
}

fn to_contract_report(report: TouchReport) -> lemnos_contract_touch::TouchReport {
    let mut out = lemnos_contract_touch::TouchReport::empty();
    for p in report.points() {
        let _ = out.push(TouchSample {
            id: p.id,
            event: to_contract_event(p.event),
            x: p.x,
            y: p.y,
            size: u16::from(p.weight),
        });
    }
    out
}

impl<I: I2c> TouchController for Ft5x06<I> {
    fn max_points(&self) -> usize {
        Ft5x06::max_points(self)
    }

    fn poll_touch(&mut self) -> Result<Option<lemnos_contract_touch::TouchReport>> {
        self.poll().map(|r| Some(to_contract_report(r)))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTouchController for Ft5x06<I> {
    fn max_points(&self) -> usize {
        Ft5x06::max_points(self)
    }

    async fn poll_touch_async(&mut self) -> Result<Option<lemnos_contract_touch::TouchReport>> {
        self.poll_async().await.map(|r| Some(to_contract_report(r)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_event_flags_12bit_coordinates_and_touch_id() {
        // Event = Down (0b00 << 6), X = 0x31F (799), ID = 2 (0x20), Y = 0x1DF (479), weight=40, area=5.
        let p_down = TouchPoint::decode([0x03, 0x1F, 0x21, 0xDF, 40, 0x50]);
        assert_eq!(
            p_down,
            TouchPoint {
                id: 2,
                event: TouchEvent::Down,
                x: 799,
                y: 479,
                weight: 40,
                area: 5,
            }
        );

        // Event = Up (0b01 << 6 = 0x40), Event = Contact (0b10 << 6 = 0x80), Reserved (0xC0).
        assert_eq!(
            TouchPoint::decode([0x40, 0x10, 0x00, 0x20, 0, 0]).event,
            TouchEvent::Up
        );
        assert_eq!(
            TouchPoint::decode([0x80, 0x10, 0x00, 0x20, 0, 0]).event,
            TouchEvent::Contact
        );
        assert_eq!(
            TouchPoint::decode([0xC0, 0x10, 0x00, 0x20, 0, 0]).event,
            TouchEvent::Reserved
        );
    }

    #[test]
    fn classifies_chip_families_and_presence() {
        assert_eq!(ChipFamily::from_chip_id(0x55), ChipFamily::Ft5x06);
        assert_eq!(ChipFamily::Ft5x06.max_points(), 5);
        assert_eq!(ChipFamily::from_chip_id(0x64), ChipFamily::Ft6x36);
        assert_eq!(ChipFamily::from_chip_id(0x36), ChipFamily::Ft6x36);
        assert_eq!(ChipFamily::from_chip_id(0x06), ChipFamily::Ft6x36);
        assert_eq!(ChipFamily::Ft6x36.max_points(), 2);

        let present = DeviceInfo {
            chip_id: 0x55,
            vendor_id: VENDOR_ID_FOCALTECH,
            firmware_version: 0x05,
            library_version: 0x3002,
        };
        assert!(present.is_present());
        assert!(present.is_focaltech_vendor());

        let floating = DeviceInfo {
            chip_id: 0xFF,
            vendor_id: 0xFF,
            ..Default::default()
        };
        assert!(!floating.is_present());
    }
}
