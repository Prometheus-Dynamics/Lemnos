//! Generic, board-agnostic AT24C32 / AT24C64 / AT24C128 / AT24C256 / AT24C512 16-bit-addressed
//! I2C EEPROM driver (`0x50..=0x57`).
//!
//! Status: `untested on board`.
//!
//! Supports zero-allocation sequential reads, automatic page-boundary write splitting using a
//! fixed stack buffer, and acknowledge polling (delay-free and delay-paced) after each page write
//! cycle. Uses pure 32-bit integer arithmetic with zero floating-point codegen and zero
//! steady-state heap allocations. Implements [`Eeprom`] and [`AsyncEeprom`].
//!
//! Device addressing (`0x50..=0x57`), 16-bit big-endian word addressing, hardware page write
//! sizes (`32` / `64` / `128` bytes), and acknowledge polling after internal write cycles follow
//! the Microchip/Atmel AT24C32/64/128/256/512 Datasheets (DS20006270 / AT24C256C / AT24C512C)
//! and Linux v6.12 `drivers/misc/eeprom/at24.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::delay::DelayNs;
use lemnos_hal::i2c::{Error as _, ErrorKind as I2cErrorKind, I2c};

#[cfg(feature = "async")]
pub use lemnos_contract_eeprom::AsyncEeprom;
pub use lemnos_contract_eeprom::{Eeprom, check_range};
pub use lemnos_core::{Result, Status};

/// Lowest valid 7-bit I2C address (`0x50`, A2..A0 = `000`).
pub const ADDR_MIN: u8 = 0x50;
/// Highest valid 7-bit I2C address (`0x57`, A2..A0 = `111`).
pub const ADDR_MAX: u8 = 0x57;
/// Default 7-bit I2C address (`0x50`).
pub const DEFAULT_ADDRESS: u8 = 0x50;
/// Largest hardware page write buffer size across supported models (`128` bytes, AT24C512).
pub const MAX_PAGE_SIZE: usize = 128;
/// Default maximum acknowledge-polling attempts per page write in [`At24c::write`].
pub const DEFAULT_ACK_POLL_RETRIES: u32 = 100;

/// Maximum 1 ms poll iterations in [`At24c::write_with_delay`] (20 ms > 5 ms max `t_WR`).
const MAX_DELAY_POLL_MS: u32 = 20;

/// Supported AT24C 16-bit-addressed I2C EEPROM models.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChipModel {
    /// AT24C32: 4 KiB (`4_096` bytes), 32-byte write pages.
    At24c32,
    /// AT24C64: 8 KiB (`8_192` bytes), 32-byte write pages.
    At24c64,
    /// AT24C128: 16 KiB (`16_384` bytes), 64-byte write pages.
    At24c128,
    /// AT24C256: 32 KiB (`32_768` bytes), 64-byte write pages.
    #[default]
    At24c256,
    /// AT24C512: 64 KiB (`65_536` bytes), 128-byte write pages.
    At24c512,
}

impl ChipModel {
    /// Total addressable EEPROM capacity in bytes.
    pub const fn capacity_bytes(self) -> u32 {
        match self {
            Self::At24c32 => 4_096,
            Self::At24c64 => 8_192,
            Self::At24c128 => 16_384,
            Self::At24c256 => 32_768,
            Self::At24c512 => 65_536,
        }
    }

    /// Hardware page write buffer size in bytes (power of two, `<= MAX_PAGE_SIZE`).
    pub const fn page_size(self) -> usize {
        match self {
            Self::At24c32 | Self::At24c64 => 32,
            Self::At24c128 | Self::At24c256 => 64,
            Self::At24c512 => 128,
        }
    }
}

/// Computes the largest contiguous write chunk starting at `offset` that fits within
/// a single hardware page of power-of-two size `page_size`.
pub const fn page_chunk_len(offset: u32, remaining: usize, page_size: usize) -> usize {
    let page_offset = (offset as usize) & (page_size - 1);
    let room = page_size - page_offset;
    if remaining < room { remaining } else { room }
}

/// Encodes a 16-bit big-endian word address followed by `chunk` into a stack buffer.
fn encode_page_write<'a>(
    buf: &'a mut [u8; 2 + MAX_PAGE_SIZE],
    addr: u32,
    chunk: &[u8],
) -> &'a [u8] {
    buf[0] = (addr >> 8) as u8;
    buf[1] = addr as u8;
    buf[2..2 + chunk.len()].copy_from_slice(chunk);
    &buf[..2 + chunk.len()]
}

/// Generic AT24C32/64/128/256/512 I2C EEPROM driver.
#[derive(Debug)]
pub struct At24c<I> {
    bus: I,
    address: u8,
    model: ChipModel,
    ack_poll_retries: u32,
}

impl<I> At24c<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` (`0x50..=0x57`) for `model`
    /// without touching hardware.
    ///
    /// Returns `Status::INVALID_ARGUMENT` if `address` is outside `0x50..=0x57`.
    pub fn new(bus: I, address: u8, model: ChipModel) -> Result<Self> {
        if !(ADDR_MIN..=ADDR_MAX).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            model,
            ack_poll_retries: DEFAULT_ACK_POLL_RETRIES,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x50`) for `model`.
    pub const fn with_default_address(bus: I, model: ChipModel) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            model,
            ack_poll_retries: DEFAULT_ACK_POLL_RETRIES,
        }
    }

    /// Sets the maximum acknowledge-polling attempts per page write used by
    /// [`write`](Self::write) and [`write_async`](Self::write_async).
    pub const fn with_ack_poll_retries(mut self, retries: u32) -> Self {
        self.ack_poll_retries = retries;
        self
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the configured EEPROM chip model.
    pub const fn model(&self) -> ChipModel {
        self.model
    }

    /// Returns total addressable EEPROM capacity in bytes.
    pub const fn capacity_bytes(&self) -> u32 {
        self.model.capacity_bytes()
    }

    /// Returns the hardware write page size in bytes.
    pub const fn page_size(&self) -> usize {
        self.model.page_size()
    }

    /// Returns the configured maximum acknowledge-polling attempts per page write.
    pub const fn ack_poll_retries(&self) -> u32 {
        self.ack_poll_retries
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

impl<I: I2c> At24c<I> {
    /// Performs a single non-blocking acknowledge poll (microchip AT24C Section
    /// "Acknowledge Polling") using a 1-byte read probe at address `0x0000`.
    ///
    /// Returns `Ok(true)` if the EEPROM acknowledged, `Ok(false)` on
    /// `NoAcknowledge` (internal write cycle still in progress), or `Err(status)`
    /// on any other bus error.
    pub fn poll_ready(&mut self) -> Result<bool> {
        let mut probe = [0u8; 1];
        match self.bus.write_read(self.address, &[0x00, 0x00], &mut probe) {
            Ok(()) => Ok(true),
            Err(err) => match err.kind() {
                I2cErrorKind::NoAcknowledge(_) => Ok(false),
                _ => Err(i2c_status(err)),
            },
        }
    }

    /// Reads `buf.len()` bytes starting at byte `offset` in zero-allocation chunks of
    /// up to [`MAX_PAGE_SIZE`] bytes.
    ///
    /// Validates bounds before touching the bus. Empty reads return `Ok(())` without
    /// issuing any I2C transaction.
    pub fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.model.capacity_bytes())?;
        if buf.is_empty() {
            return Ok(());
        }
        let mut cur_addr = offset;
        let mut remaining = buf;
        while !remaining.is_empty() {
            let chunk_len = remaining.len().min(MAX_PAGE_SIZE);
            let (chunk, rest) = remaining.split_at_mut(chunk_len);
            let addr_bytes = [(cur_addr >> 8) as u8, cur_addr as u8];
            self.bus
                .write_read(self.address, &addr_bytes, chunk)
                .map_err(i2c_status)?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    /// Writes `data` starting at byte `offset`, splitting writes at hardware page
    /// boundaries and performing delay-free acknowledge polling up to
    /// [`ack_poll_retries`](Self::ack_poll_retries) attempts after each page write.
    ///
    /// Validates bounds before touching the bus. Empty writes return `Ok(())` without
    /// issuing any I2C transaction. Returns `Status::TIMED_OUT` if polling exhausts
    /// retries while the device continues to NACK.
    pub fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        check_range(offset, data.len(), self.model.capacity_bytes())?;
        if data.is_empty() {
            return Ok(());
        }
        let page_size = self.model.page_size();
        let mut cur_addr = offset;
        let mut remaining = data;
        while !remaining.is_empty() {
            let chunk_len = page_chunk_len(cur_addr, remaining.len(), page_size);
            let (chunk, rest) = remaining.split_at(chunk_len);
            self.write_page_chunk(cur_addr, chunk)?;
            self.wait_ready()?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    /// Writes `data` starting at byte `offset`, splitting writes at hardware page
    /// boundaries and polling acknowledge every 1 ms via `delay` (up to 20 ms per page)
    /// until each internal write cycle completes.
    ///
    /// Validates bounds before touching the bus. Empty writes return `Ok(())` without
    /// touching the bus or `delay`. Returns `Status::TIMED_OUT` if the device is still
    /// NACKing after 20 ms.
    pub fn write_with_delay<D: DelayNs>(
        &mut self,
        offset: u32,
        data: &[u8],
        delay: &mut D,
    ) -> Result<()> {
        check_range(offset, data.len(), self.model.capacity_bytes())?;
        if data.is_empty() {
            return Ok(());
        }
        let page_size = self.model.page_size();
        let mut cur_addr = offset;
        let mut remaining = data;
        while !remaining.is_empty() {
            let chunk_len = page_chunk_len(cur_addr, remaining.len(), page_size);
            let (chunk, rest) = remaining.split_at(chunk_len);
            self.write_page_chunk(cur_addr, chunk)?;
            self.wait_ready_with_delay(delay)?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    fn write_page_chunk(&mut self, addr: u32, chunk: &[u8]) -> Result<()> {
        let mut buf = [0u8; 2 + MAX_PAGE_SIZE];
        let packet = encode_page_write(&mut buf, addr, chunk);
        self.bus.write(self.address, packet).map_err(i2c_status)
    }

    fn wait_ready(&mut self) -> Result<()> {
        for _ in 0..self.ack_poll_retries {
            if self.poll_ready()? {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    fn wait_ready_with_delay<D: DelayNs>(&mut self, delay: &mut D) -> Result<()> {
        for _ in 0..MAX_DELAY_POLL_MS {
            if self.poll_ready()? {
                return Ok(());
            }
            delay.delay_ms(1);
        }
        Err(Status::TIMED_OUT)
    }
}

impl<I: I2c> Eeprom for At24c<I> {
    fn capacity_bytes(&self) -> u32 {
        self.model.capacity_bytes()
    }

    fn page_size(&self) -> usize {
        self.model.page_size()
    }

    fn read(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        At24c::read(self, offset, buf)
    }

    fn write(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        At24c::write(self, offset, data)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> At24c<I> {
    /// Async twin of [`poll_ready`](Self::poll_ready).
    pub async fn poll_ready_async(&mut self) -> Result<bool> {
        let mut probe = [0u8; 1];
        match self
            .bus
            .write_read(self.address, &[0x00, 0x00], &mut probe)
            .await
        {
            Ok(()) => Ok(true),
            Err(err) => match err.kind() {
                I2cErrorKind::NoAcknowledge(_) => Ok(false),
                _ => Err(i2c_status(err)),
            },
        }
    }

    /// Async twin of [`read`](Self::read).
    pub async fn read_async(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        check_range(offset, buf.len(), self.model.capacity_bytes())?;
        if buf.is_empty() {
            return Ok(());
        }
        let mut cur_addr = offset;
        let mut remaining = buf;
        while !remaining.is_empty() {
            let chunk_len = remaining.len().min(MAX_PAGE_SIZE);
            let (chunk, rest) = remaining.split_at_mut(chunk_len);
            let addr_bytes = [(cur_addr >> 8) as u8, cur_addr as u8];
            self.bus
                .write_read(self.address, &addr_bytes, chunk)
                .await
                .map_err(i2c_status)?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    /// Async twin of [`write`](Self::write).
    pub async fn write_async(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        check_range(offset, data.len(), self.model.capacity_bytes())?;
        if data.is_empty() {
            return Ok(());
        }
        let page_size = self.model.page_size();
        let mut cur_addr = offset;
        let mut remaining = data;
        while !remaining.is_empty() {
            let chunk_len = page_chunk_len(cur_addr, remaining.len(), page_size);
            let (chunk, rest) = remaining.split_at(chunk_len);
            self.write_page_chunk_async(cur_addr, chunk).await?;
            self.wait_ready_async().await?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    /// Async twin of [`write_with_delay`](Self::write_with_delay).
    pub async fn write_with_delay_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        offset: u32,
        data: &[u8],
        delay: &mut D,
    ) -> Result<()> {
        check_range(offset, data.len(), self.model.capacity_bytes())?;
        if data.is_empty() {
            return Ok(());
        }
        let page_size = self.model.page_size();
        let mut cur_addr = offset;
        let mut remaining = data;
        while !remaining.is_empty() {
            let chunk_len = page_chunk_len(cur_addr, remaining.len(), page_size);
            let (chunk, rest) = remaining.split_at(chunk_len);
            self.write_page_chunk_async(cur_addr, chunk).await?;
            self.wait_ready_with_delay_async(delay).await?;
            cur_addr += chunk_len as u32;
            remaining = rest;
        }
        Ok(())
    }

    async fn write_page_chunk_async(&mut self, addr: u32, chunk: &[u8]) -> Result<()> {
        let mut buf = [0u8; 2 + MAX_PAGE_SIZE];
        let packet = encode_page_write(&mut buf, addr, chunk);
        self.bus
            .write(self.address, packet)
            .await
            .map_err(i2c_status)
    }

    async fn wait_ready_async(&mut self) -> Result<()> {
        for _ in 0..self.ack_poll_retries {
            if self.poll_ready_async().await? {
                return Ok(());
            }
        }
        Err(Status::TIMED_OUT)
    }

    async fn wait_ready_with_delay_async<D: lemnos_hal::asynch::delay::DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<()> {
        for _ in 0..MAX_DELAY_POLL_MS {
            if self.poll_ready_async().await? {
                return Ok(());
            }
            delay.delay_ms(1).await;
        }
        Err(Status::TIMED_OUT)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncEeprom for At24c<I> {
    fn capacity_bytes(&self) -> u32 {
        self.model.capacity_bytes()
    }

    fn page_size(&self) -> usize {
        self.model.page_size()
    }

    async fn read_async(&mut self, offset: u32, buf: &mut [u8]) -> Result<()> {
        At24c::read_async(self, offset, buf).await
    }

    async fn write_async(&mut self, offset: u32, data: &[u8]) -> Result<()> {
        At24c::write_async(self, offset, data).await
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chip_model_geometry_matches_datasheets() {
        assert_eq!(ChipModel::default(), ChipModel::At24c256);

        assert_eq!(ChipModel::At24c32.capacity_bytes(), 4_096);
        assert_eq!(ChipModel::At24c32.page_size(), 32);

        assert_eq!(ChipModel::At24c64.capacity_bytes(), 8_192);
        assert_eq!(ChipModel::At24c64.page_size(), 32);

        assert_eq!(ChipModel::At24c128.capacity_bytes(), 16_384);
        assert_eq!(ChipModel::At24c128.page_size(), 64);

        assert_eq!(ChipModel::At24c256.capacity_bytes(), 32_768);
        assert_eq!(ChipModel::At24c256.page_size(), 64);

        assert_eq!(ChipModel::At24c512.capacity_bytes(), 65_536);
        assert_eq!(ChipModel::At24c512.page_size(), 128);

        for model in [
            ChipModel::At24c32,
            ChipModel::At24c64,
            ChipModel::At24c128,
            ChipModel::At24c256,
            ChipModel::At24c512,
        ] {
            let page = model.page_size();
            assert!(page.is_power_of_two());
            assert!(page <= MAX_PAGE_SIZE);
        }
    }

    #[test]
    fn page_chunk_len_splits_unaligned_and_aligned_ranges() {
        // AT24C64 (32-byte pages), offset 30, len 100 -> chunks 2, 32, 32, 32, 2
        let mut offset = 30u32;
        let mut remaining = 100usize;
        let mut chunks = [0usize; 5];
        for slot in &mut chunks {
            let n = page_chunk_len(offset, remaining, 32);
            *slot = n;
            offset += n as u32;
            remaining -= n;
        }
        assert_eq!(chunks, [2, 32, 32, 32, 2]);
        assert_eq!(remaining, 0);
        assert_eq!(offset, 130);

        // AT24C512 (128-byte pages), offset 65400, len 136 -> chunks 8 (to 65408), 128 (to 65536)
        assert_eq!(page_chunk_len(65_400, 136, 128), 8);
        assert_eq!(page_chunk_len(65_408, 128, 128), 128);

        // Single byte at page end
        assert_eq!(page_chunk_len(63, 1, 64), 1);
        assert_eq!(page_chunk_len(63, 5, 64), 1);
    }

    #[test]
    fn encode_page_write_formats_big_endian_word_address() {
        let mut buf = [0u8; 2 + MAX_PAGE_SIZE];
        let pkt = encode_page_write(&mut buf, 0x1234, &[0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(pkt, &[0x12, 0x34, 0xDE, 0xAD, 0xBE, 0xEF]);

        let pkt_high = encode_page_write(&mut buf, 0xFFFE, &[0x11, 0x22]);
        assert_eq!(pkt_high, &[0xFF, 0xFE, 0x11, 0x22]);
    }
}
