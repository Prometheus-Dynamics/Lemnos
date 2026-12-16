//! Generic, board-agnostic Goodix GT911 (5-point) and GT9271 (10-point) capacitive touch
//! controller driver over I2C (16-bit big-endian register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the controller over an embedded-hal 1.0 [`I2c`] bus. Reset/interrupt
//! pin strapping (which selects `0x5D` vs `0x14`), I2C pull-ups and display-coordinate rotation
//! belong to the board crate.
//!
//! Register addresses (`0x8140` product info block, `0x814E` coordinate status, `0x814F` 8-byte
//! contact records, `0x8047` configuration table) and buffer-ready handshake (writing `0x00` back
//! to `0x814E` after reading) follow the Goodix GT911/GT9271 Programming Guides and upstream Linux
//! kernel v6.12 (`drivers/input/touchscreen/goodix.{h,c}`).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_touch::AsyncTouchController;
pub use lemnos_contract_touch::{TouchController, TouchEvent, TouchSample};
pub use lemnos_core::{Result, Status};

/// Primary 7-bit I2C address (`INT` held low during reset).
pub const ADDR_PRIMARY: u8 = 0x5D;
/// Secondary 7-bit I2C address (`INT` held high during reset).
pub const ADDR_SECONDARY: u8 = 0x14;
/// Default 7-bit I2C address (`ADDR_PRIMARY`).
pub const DEFAULT_ADDRESS: u8 = ADDR_PRIMARY;

/// Maximum simultaneous touch contacts reported by GT911.
pub const GT911_MAX_POINTS: usize = 5;
/// Maximum simultaneous touch contacts reported by GT9271.
pub const GT9271_MAX_POINTS: usize = 10;
/// Maximum simultaneous touch contacts supported in [`TouchReport`] (GT9271 capacity, zero-alloc).
pub const MAX_POINTS: usize = GT9271_MAX_POINTS;

/// Bytes per contact record starting at [`reg::POINT_1`].
const POINT_BYTES: usize = 8;

/// `STATUS` (`0x814E`) bit flags.
const STATUS_BUFFER_READY: u8 = 1 << 7;
const STATUS_LARGE_DETECT: u8 = 1 << 6;
const STATUS_HAVE_KEY: u8 = 1 << 4;
const STATUS_TOUCH_MASK: u8 = 0x0F;

/// Goodix GT911 16-bit register map (GT911 Programming Guide and Linux v6.12
/// `drivers/input/touchscreen/goodix.{h,c}`).
pub mod reg {
    /// Start of the writable configuration block (`0x8047..=0x80FF`).
    pub const CONFIG_DATA: u16 = 0x8047;
    /// Configured X-axis output maximum (2 bytes little-endian, inside config block).
    pub const CONFIG_X_MAX: u16 = 0x8048;
    /// Configured Y-axis output maximum (2 bytes little-endian, inside config block).
    pub const CONFIG_Y_MAX: u16 = 0x804A;
    /// 4-byte ASCII product identifier (for example `b"911\0"`).
    pub const PRODUCT_ID: u16 = 0x8140;
    /// 2-byte little-endian firmware version.
    pub const FIRMWARE_VERSION: u16 = 0x8144;
    /// 2-byte little-endian active X-axis coordinate resolution (read-only).
    pub const X_RESOLUTION: u16 = 0x8146;
    /// 2-byte little-endian active Y-axis coordinate resolution (read-only).
    pub const Y_RESOLUTION: u16 = 0x8148;
    /// 1-byte module vendor identifier (read-only).
    pub const VENDOR_ID: u16 = 0x814A;
    /// Coordinate status register (bit 7 = ready, bits `[3:0]` = point count; write `0x00` to
    /// clear after reading).
    pub const STATUS: u16 = 0x814E;
    /// Start of the 8-byte touch contact records (`0x814F..`, 5 slots on GT911, 10 on GT9271).
    pub const POINT_1: u16 = 0x814F;
}

/// Supported Goodix GT9xx controller family variants sharing the `0x8140..=0x814E` register map.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Controller {
    /// GT911-class controller (up to 5 simultaneous touch points).
    Gt911,
    /// GT9271-class controller (up to 10 simultaneous touch points).
    Gt9271,
}

impl Controller {
    /// Maximum simultaneous touch contacts supported by this controller variant.
    pub const fn max_points(self) -> usize {
        match self {
            Self::Gt911 => GT911_MAX_POINTS,
            Self::Gt9271 => GT9271_MAX_POINTS,
        }
    }
}

/// Product identity and active resolution read from `0x8140..=0x814A`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProductInfo {
    /// 4-byte ASCII product ID (typically `b"911\0"` for GT911 or `b"9271"` for GT9271).
    pub product_id: [u8; 4],
    /// Firmware version (little-endian `u16` from `0x8144..=0x8145`).
    pub firmware_version: u16,
    /// Active X coordinate maximum (little-endian `u16` from `0x8146..=0x8147`).
    pub x_max: u16,
    /// Active Y coordinate maximum (little-endian `u16` from `0x8148..=0x8149`).
    pub y_max: u16,
    /// Vendor identifier (`0x814A`).
    pub vendor_id: u8,
}

impl ProductInfo {
    /// Returns the product ID bytes up to the first NUL byte as UTF-8, if valid.
    pub fn product_id_str(&self) -> Option<&str> {
        let len = self
            .product_id
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.product_id.len());
        core::str::from_utf8(&self.product_id[..len]).ok()
    }

    /// Whether the product ID identifies a GT911 controller (`"911"` prefix).
    pub const fn is_gt911(&self) -> bool {
        self.product_id[0] == b'9' && self.product_id[1] == b'1' && self.product_id[2] == b'1'
    }

    /// Whether the product ID identifies a GT9271 controller (`"9271"`).
    pub const fn is_gt9271(&self) -> bool {
        self.product_id[0] == b'9'
            && self.product_id[1] == b'2'
            && self.product_id[2] == b'7'
            && self.product_id[3] == b'1'
    }

    /// Identifies a supported GT9xx controller variant from the product ID bytes.
    pub const fn controller(&self) -> Option<Controller> {
        if self.is_gt911() {
            Some(Controller::Gt911)
        } else if self.is_gt9271()
            || (self.product_id[0] == b'9'
                && self.product_id[1] == b'2'
                && (self.product_id[2] == b'7' || self.product_id[2] == b'8')
                && self.product_id[3] == 0)
        {
            Some(Controller::Gt9271)
        } else {
            None
        }
    }
}

/// One active touch contact decoded from an 8-byte GT9xx point record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchPoint {
    /// Hardware tracking identifier (`0..=15`).
    pub id: u8,
    /// X coordinate in controller counts (`0..x_max`).
    pub x: u16,
    /// Y coordinate in controller counts (`0..y_max`).
    pub y: u16,
    /// Contact area / size reported by the controller.
    pub size: u16,
}

/// Fixed-capacity snapshot of up to [`MAX_POINTS`] simultaneous touch contacts (zero allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchReport {
    /// Number of valid entries in `points` (`0..=10`; `0` indicates all fingers released).
    pub count: u8,
    /// Large-area touch (for example palm) detected (`STATUS` bit 6).
    pub large_detect: bool,
    /// Capacitive key active (`STATUS` bit 4).
    pub have_key: bool,
    points: [TouchPoint; MAX_POINTS],
}

impl TouchReport {
    /// The active touch points in this report (`0..=10`).
    pub fn points(&self) -> &[TouchPoint] {
        &self.points[..usize::from(self.count).min(MAX_POINTS)]
    }

    /// Whether no fingers are currently touching (`count == 0`).
    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }
}

/// Generic Goodix GT911 / GT9271 capacitive touch controller driver over I2C.
#[derive(Debug)]
pub struct Gt911<I> {
    bus: I,
    address: u8,
    max_points: u8,
    controller: Option<Controller>,
}

impl<I> Gt911<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Defaults to [`MAX_POINTS`] (10) accepted contacts; call [`with_controller`](Self::with_controller)
    /// or [`probe`](Self::probe) to narrow to a specific variant's limit (5 for GT911, 10 for GT9271).
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            max_points: MAX_POINTS as u8,
            controller: None,
        })
    }

    /// Configures the expected controller variant and its maximum contact count.
    pub const fn with_controller(mut self, controller: Controller) -> Self {
        self.controller = Some(controller);
        self.max_points = controller.max_points() as u8;
        self
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// The detected or configured controller variant, if known.
    pub const fn controller(&self) -> Option<Controller> {
        self.controller
    }

    /// Maximum simultaneous touch points accepted by [`poll`](Self::poll).
    pub const fn max_points(&self) -> usize {
        self.max_points as usize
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
}

impl<I: I2c> Gt911<I> {
    /// Probes the standard GT9xx addresses ([`ADDR_PRIMARY`] `0x5D`, then [`ADDR_SECONDARY`]
    /// `0x14`) and returns a driver bound to the first address whose product ID identifies a
    /// supported controller (`"911"` for GT911 or `"9271"` for GT9271), setting `max_points`
    /// accordingly. Returns `NO_DEVICE` if neither address answers as a supported controller.
    pub fn probe(mut bus: I) -> Result<Self> {
        for addr in [ADDR_PRIMARY, ADDR_SECONDARY] {
            let mut candidate = Self {
                bus,
                address: addr,
                max_points: MAX_POINTS as u8,
                controller: None,
            };
            if let Ok(info) = candidate.read_info()
                && let Some(controller) = info.controller()
            {
                candidate.controller = Some(controller);
                candidate.max_points = controller.max_points() as u8;
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Reads product ID, firmware version, active X/Y resolution, and vendor ID in one 11-byte
    /// burst starting at [`reg::PRODUCT_ID`] (`0x8140..=0x814A`).
    pub fn read_info(&mut self) -> Result<ProductInfo> {
        let mut buf = [0u8; 11];
        self.read_burst(reg::PRODUCT_ID, &mut buf)?;
        Ok(ProductInfo {
            product_id: [buf[0], buf[1], buf[2], buf[3]],
            firmware_version: u16::from_le_bytes([buf[4], buf[5]]),
            x_max: u16::from_le_bytes([buf[6], buf[7]]),
            y_max: u16::from_le_bytes([buf[8], buf[9]]),
            vendor_id: buf[10],
        })
    }

    /// Reads the active `(x_max, y_max)` coordinate resolution from `0x8146..=0x8149`.
    pub fn read_resolution(&mut self) -> Result<(u16, u16)> {
        let mut buf = [0u8; 4];
        self.read_burst(reg::X_RESOLUTION, &mut buf)?;
        Ok((
            u16::from_le_bytes([buf[0], buf[1]]),
            u16::from_le_bytes([buf[2], buf[3]]),
        ))
    }

    /// Polls [`reg::STATUS`] (`0x814E`) for a fresh touch report.
    ///
    /// - Returns `Ok(None)` when the buffer-ready flag (bit 7) is clear.
    /// - Returns `Ok(Some(report))` when fresh data is available (including `report.count == 0`
    ///   for finger-up events) and clears `STATUS` to `0x00` so the controller can update again.
    /// - Returns `Err(Status::IO)` (after clearing `STATUS`) if the hardware reports more than
    ///   [`MAX_POINTS`] contacts.
    pub fn poll(&mut self) -> Result<Option<TouchReport>> {
        let mut status_buf = [0u8; 1];
        self.read_burst(reg::STATUS, &mut status_buf)?;
        let status = status_buf[0];

        if status & STATUS_BUFFER_READY == 0 {
            return Ok(None);
        }

        let count = status & STATUS_TOUCH_MASK;
        let count_usize = usize::from(count);
        if count_usize > self.max_points() || count_usize > MAX_POINTS {
            let _ = self.clear_status();
            return Err(Status::IO);
        }

        let mut points = [TouchPoint::default(); MAX_POINTS];
        if count_usize > 0 {
            let mut raw = [0u8; MAX_POINTS * POINT_BYTES];
            let used = count_usize * POINT_BYTES;
            self.read_burst(reg::POINT_1, &mut raw[..used])?;
            for (dst, chunk) in points[..count_usize]
                .iter_mut()
                .zip(raw[..used].as_chunks::<POINT_BYTES>().0)
            {
                *dst = TouchPoint {
                    id: chunk[0] & 0x0F,
                    x: u16::from_le_bytes([chunk[1], chunk[2]]),
                    y: u16::from_le_bytes([chunk[3], chunk[4]]),
                    size: u16::from_le_bytes([chunk[5], chunk[6]]),
                };
            }
        }

        self.clear_status()?;
        Ok(Some(TouchReport {
            count,
            large_detect: status & STATUS_LARGE_DETECT != 0,
            have_key: status & STATUS_HAVE_KEY != 0,
            points,
        }))
    }

    /// Clears the coordinate buffer-ready flag by writing `0x00` to [`reg::STATUS`] (`0x814E`).
    pub fn clear_status(&mut self) -> Result<()> {
        let [hi, lo] = reg::STATUS.to_be_bytes();
        self.bus
            .write(self.address, &[hi, lo, 0x00])
            .map_err(i2c_status)
    }

    fn read_burst(&mut self, start: u16, buf: &mut [u8]) -> Result<()> {
        let addr = start.to_be_bytes();
        self.bus
            .write_read(self.address, &addr, buf)
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Gt911<I> {
    /// Async twin of [`probe`](Self::probe).
    pub async fn probe_async(mut bus: I) -> Result<Self> {
        for addr in [ADDR_PRIMARY, ADDR_SECONDARY] {
            let mut candidate = Self {
                bus,
                address: addr,
                max_points: MAX_POINTS as u8,
                controller: None,
            };
            if let Ok(info) = candidate.read_info_async().await
                && let Some(controller) = info.controller()
            {
                candidate.controller = Some(controller);
                candidate.max_points = controller.max_points() as u8;
                return Ok(candidate);
            }
            bus = candidate.bus;
        }
        Err(Status::NO_DEVICE)
    }

    /// Async twin of [`read_info`](Self::read_info).
    pub async fn read_info_async(&mut self) -> Result<ProductInfo> {
        let mut buf = [0u8; 11];
        self.read_burst_async(reg::PRODUCT_ID, &mut buf).await?;
        Ok(ProductInfo {
            product_id: [buf[0], buf[1], buf[2], buf[3]],
            firmware_version: u16::from_le_bytes([buf[4], buf[5]]),
            x_max: u16::from_le_bytes([buf[6], buf[7]]),
            y_max: u16::from_le_bytes([buf[8], buf[9]]),
            vendor_id: buf[10],
        })
    }

    /// Async twin of [`read_resolution`](Self::read_resolution).
    pub async fn read_resolution_async(&mut self) -> Result<(u16, u16)> {
        let mut buf = [0u8; 4];
        self.read_burst_async(reg::X_RESOLUTION, &mut buf).await?;
        Ok((
            u16::from_le_bytes([buf[0], buf[1]]),
            u16::from_le_bytes([buf[2], buf[3]]),
        ))
    }

    /// Async twin of [`poll`](Self::poll).
    pub async fn poll_async(&mut self) -> Result<Option<TouchReport>> {
        let mut status_buf = [0u8; 1];
        self.read_burst_async(reg::STATUS, &mut status_buf).await?;
        let status = status_buf[0];

        if status & STATUS_BUFFER_READY == 0 {
            return Ok(None);
        }

        let count = status & STATUS_TOUCH_MASK;
        let count_usize = usize::from(count);
        if count_usize > self.max_points() || count_usize > MAX_POINTS {
            let _ = self.clear_status_async().await;
            return Err(Status::IO);
        }

        let mut points = [TouchPoint::default(); MAX_POINTS];
        if count_usize > 0 {
            let mut raw = [0u8; MAX_POINTS * POINT_BYTES];
            let used = count_usize * POINT_BYTES;
            self.read_burst_async(reg::POINT_1, &mut raw[..used])
                .await?;
            for (dst, chunk) in points[..count_usize]
                .iter_mut()
                .zip(raw[..used].as_chunks::<POINT_BYTES>().0)
            {
                *dst = TouchPoint {
                    id: chunk[0] & 0x0F,
                    x: u16::from_le_bytes([chunk[1], chunk[2]]),
                    y: u16::from_le_bytes([chunk[3], chunk[4]]),
                    size: u16::from_le_bytes([chunk[5], chunk[6]]),
                };
            }
        }

        self.clear_status_async().await?;
        Ok(Some(TouchReport {
            count,
            large_detect: status & STATUS_LARGE_DETECT != 0,
            have_key: status & STATUS_HAVE_KEY != 0,
            points,
        }))
    }

    /// Async twin of [`clear_status`](Self::clear_status).
    pub async fn clear_status_async(&mut self) -> Result<()> {
        let [hi, lo] = reg::STATUS.to_be_bytes();
        self.bus
            .write(self.address, &[hi, lo, 0x00])
            .await
            .map_err(i2c_status)
    }

    async fn read_burst_async(&mut self, start: u16, buf: &mut [u8]) -> Result<()> {
        let addr = start.to_be_bytes();
        self.bus
            .write_read(self.address, &addr, buf)
            .await
            .map_err(i2c_status)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

fn to_contract_report(report: TouchReport) -> lemnos_contract_touch::TouchReport {
    let mut out = lemnos_contract_touch::TouchReport::empty();
    for p in report.points() {
        let _ = out.push(TouchSample {
            id: p.id,
            event: TouchEvent::Contact,
            x: p.x,
            y: p.y,
            size: p.size,
        });
    }
    out
}

impl<I: I2c> TouchController for Gt911<I> {
    fn max_points(&self) -> usize {
        Gt911::max_points(self)
    }

    fn poll_touch(&mut self) -> Result<Option<lemnos_contract_touch::TouchReport>> {
        self.poll().map(|opt| opt.map(to_contract_report))
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTouchController for Gt911<I> {
    fn max_points(&self) -> usize {
        Gt911::max_points(self)
    }

    async fn poll_touch_async(&mut self) -> Result<Option<lemnos_contract_touch::TouchReport>> {
        self.poll_async()
            .await
            .map(|opt| opt.map(to_contract_report))
    }
}
