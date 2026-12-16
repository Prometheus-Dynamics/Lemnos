//! Generic, board-agnostic Solomon Systech SSD1306 monochrome OLED display driver over I2C
//! (`0x3C` / `0x3D`, `128x64` and `128x32` panels).
//!
//! Status: `untested on board`.
//!
//! Every command sequence, window blit, full-framebuffer flush, dirty-page partial flush, and
//! clear operates in `#![no_std]` with zero floating-point codegen and zero heap allocations
//! (using a fixed 129-byte stack packet buffer per I2C data burst). All caller-supplied
//! coordinates, page indices, and slice lengths are checked with overflow-safe arithmetic before
//! any bus write.
//!
//! Command opcodes, I2C control bytes (`0x00` command stream, `0x40` GDDRAM data stream), charge
//! pump / COM pin configuration, and addressing modes follow the Solomon Systech SSD1306
//! Datasheet (Rev. 1.1) and Linux v6.12 `drivers/video/fbdev/ssd1307fb.c`.

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

pub use lemnos_core::{Result, Status};

/// 7-bit I2C address when `SA0` (`D/C#`) is tied low (default on most modules).
pub const ADDR_LOW: u8 = 0x3C;
/// 7-bit I2C address when `SA0` (`D/C#`) is tied high.
pub const ADDR_HIGH: u8 = 0x3D;
/// Default 7-bit I2C address (`ADDR_LOW` = `0x3C`).
pub const DEFAULT_ADDRESS: u8 = ADDR_LOW;

/// I2C control byte prefix for a contiguous stream of command bytes (`Co = 0, D/C# = 0`).
pub const CTRL_CMD_STREAM: u8 = 0x00;
/// I2C control byte prefix for a contiguous stream of GDDRAM data bytes (`Co = 0, D/C# = 1`).
pub const CTRL_DATA_STREAM: u8 = 0x40;

/// Maximum panel width in columns (128 pixels = 128 bytes per 8-row page).
pub const MAX_WIDTH: usize = 128;

/// SSD1306 command opcodes (SSD1306 Datasheet Rev. 1.1 Table 9-1).
pub mod cmd {
    /// Page addressing mode: lower column start nibble (`0x00..=0x0F`).
    pub const SET_LOWER_COL_MASK: u8 = 0x00;
    /// Page addressing mode: higher column start nibble (`0x10..=0x1F`).
    pub const SET_HIGHER_COL_MASK: u8 = 0x10;
    /// Set memory addressing mode (`0x00` horizontal, `0x01` vertical, `0x02` page).
    pub const SET_MEMORY_ADDR_MODE: u8 = 0x20;
    /// Set column address range (`start`, `end`) for horizontal/vertical addressing.
    pub const SET_COLUMN_ADDR: u8 = 0x21;
    /// Set page address range (`start`, `end`) for horizontal/vertical addressing.
    pub const SET_PAGE_ADDR: u8 = 0x22;
    /// Deactivate hardware scrolling.
    pub const DEACTIVATE_SCROLL: u8 = 0x2E;
    /// Activate hardware scrolling.
    pub const ACTIVATE_SCROLL: u8 = 0x2F;
    /// Set display RAM start line (`0x40 | line`, `line` in `0..=63`).
    pub const SET_START_LINE_BASE: u8 = 0x40;
    /// Set contrast control (`0x00..=0xFF`).
    pub const SET_CONTRAST: u8 = 0x81;
    /// Charge pump setting (`0x14` internal DC/DC enabled, `0x10` external VCC).
    pub const CHARGE_PUMP: u8 = 0x8D;
    /// Segment remap: column 0 mapped to SEG0.
    pub const SEG_REMAP_NORMAL: u8 = 0xA0;
    /// Segment remap: column 127 mapped to SEG0.
    pub const SEG_REMAP_MIRROR: u8 = 0xA1;
    /// Entire display follows GDDRAM contents.
    pub const DISPLAY_ALL_ON_RESUME: u8 = 0xA4;
    /// Force entire display ON regardless of GDDRAM contents.
    pub const DISPLAY_ALL_ON: u8 = 0xA5;
    /// Normal display polarity (`1` bit = lit pixel).
    pub const NORMAL_DISPLAY: u8 = 0xA6;
    /// Inverted display polarity (`0` bit = lit pixel).
    pub const INVERT_DISPLAY: u8 = 0xA7;
    /// Set multiplex ratio (`height - 1`, `15..=63`).
    pub const SET_MULTIPLEX_RATIO: u8 = 0xA8;
    /// Display OFF (sleep mode).
    pub const DISPLAY_OFF: u8 = 0xAE;
    /// Display ON (normal mode).
    pub const DISPLAY_ON: u8 = 0xAF;
    /// Page addressing mode: set GDDRAM page start address (`0xB0..=0xB7`).
    pub const SET_PAGE_START_BASE: u8 = 0xB0;
    /// COM output scan direction: normal (`COM0` to `COM[N-1]`).
    pub const COM_SCAN_INC: u8 = 0xC0;
    /// COM output scan direction: remapped (`COM[N-1]` to `COM0`).
    pub const COM_SCAN_DEC: u8 = 0xC8;
    /// Set vertical display offset (`0x00..=0x3F`).
    pub const SET_DISPLAY_OFFSET: u8 = 0xD3;
    /// Set display clock divide ratio and oscillator frequency.
    pub const SET_DISPLAY_CLOCK_DIV: u8 = 0xD5;
    /// Set pre-charge period.
    pub const SET_PRECHARGE: u8 = 0xD9;
    /// Set COM pins hardware configuration (`0x12` 128x64, `0x02` 128x32).
    pub const SET_COM_PINS: u8 = 0xDA;
    /// Set VCOMH deselect level.
    pub const SET_VCOMH_DESELECT: u8 = 0xDB;
    /// No operation.
    pub const NOP: u8 = 0xE3;
}

/// Supported SSD1306 panel geometries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DisplaySize {
    /// 128 x 64 pixels (8 pages of 128 bytes = 1024-byte 1-bpp framebuffer).
    #[default]
    Size128x64,
    /// 128 x 32 pixels (4 pages of 128 bytes = 512-byte 1-bpp framebuffer).
    Size128x32,
}

impl DisplaySize {
    /// Panel width in pixels (always 128).
    pub const fn width(self) -> u8 {
        128
    }

    /// Panel height in pixels (`64` or `32`).
    pub const fn height(self) -> u8 {
        match self {
            Self::Size128x64 => 64,
            Self::Size128x32 => 32,
        }
    }

    /// Number of 8-pixel-tall GDDRAM pages (`8` or `4`).
    pub const fn pages(self) -> u8 {
        match self {
            Self::Size128x64 => 8,
            Self::Size128x32 => 4,
        }
    }

    /// Required 1-bpp framebuffer size in bytes (`1024` or `512`).
    pub const fn buffer_len(self) -> usize {
        (self.width() as usize) * (self.pages() as usize)
    }

    /// Bitmask of valid page bits for [`DirtyPages`].
    pub const fn page_mask(self) -> u8 {
        match self {
            Self::Size128x64 => 0xFF,
            Self::Size128x32 => 0x0F,
        }
    }

    const fn com_pins_value(self) -> u8 {
        match self {
            Self::Size128x64 => 0x12,
            Self::Size128x32 => 0x02,
        }
    }
}

/// SSD1306 GDDRAM addressing mode (`SET_MEMORY_ADDR_MODE`, `0x20`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum AddressingMode {
    /// Horizontal addressing: column advances first, wraps to next page.
    #[default]
    Horizontal = 0x00,
    /// Vertical addressing: page advances first, wraps to next column.
    Vertical = 0x01,
    /// Page addressing: column advances within a single selected page.
    Page = 0x02,
}

/// Panel VCC supply mode (selects charge-pump enable and pre-charge period).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ChargePump {
    /// Internal DC/DC charge pump enabled (`0x14`, pre-charge `0xF1`). Default for 3.3 V modules.
    #[default]
    Internal,
    /// External panel VCC supplied (`0x10`, pre-charge `0x22`).
    External,
}

impl ChargePump {
    const fn charge_pump_arg(self) -> u8 {
        match self {
            Self::Internal => 0x14,
            Self::External => 0x10,
        }
    }

    const fn precharge_arg(self) -> u8 {
        match self {
            Self::Internal => 0xF1,
            Self::External => 0x22,
        }
    }
}

/// Initialization parameters for [`Ssd1306::init`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayConfig {
    /// Panel dimensions (`128x64` or `128x32`).
    pub size: DisplaySize,
    /// Internal charge pump vs external VCC.
    pub charge_pump: ChargePump,
    /// Mirror columns horizontally (`false` = standard upright `SEG_REMAP_MIRROR` `0xA1`).
    pub flip_horizontal: bool,
    /// Flip rows vertically (`false` = standard upright `COM_SCAN_DEC` `0xC8`).
    pub flip_vertical: bool,
    /// Initial contrast register (`0x00..=0xFF`, default `0xCF`).
    pub contrast: u8,
    /// Start inverted (`0xA7`) instead of normal (`0xA6`).
    pub inverted: bool,
    /// Initial GDDRAM addressing mode (default [`AddressingMode::Horizontal`]).
    pub addressing: AddressingMode,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            size: DisplaySize::Size128x64,
            charge_pump: ChargePump::Internal,
            flip_horizontal: false,
            flip_vertical: false,
            contrast: 0xCF,
            inverted: false,
            addressing: AddressingMode::Horizontal,
        }
    }
}

/// Zero-allocation bitmask tracking which 8-row GDDRAM pages changed since the last flush.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DirtyPages(u8);

impl DirtyPages {
    /// Creates an empty dirty set.
    pub const fn new() -> Self {
        Self(0)
    }

    /// Marks a single page (`0..8`) dirty. Out-of-range page indices are ignored.
    pub fn mark_page(&mut self, page: u8) {
        if page < 8 {
            self.0 |= 1u8 << page;
        }
    }

    /// Marks every page belonging to `size` dirty.
    pub fn mark_all(&mut self, size: DisplaySize) {
        self.0 |= size.page_mask();
    }

    /// Marks every page overlapping pixel rectangle `(x, y, w, h)` within `size`.
    pub fn mark_rect(&mut self, size: DisplaySize, x: u8, y: u8, w: u8, h: u8) {
        if w == 0 || h == 0 || x >= size.width() || y >= size.height() {
            return;
        }
        let max_y = (size.height() - 1) as u16;
        let y_end = ((y as u16) + (h as u16) - 1).min(max_y) as u8;
        let p_start = y / 8;
        let p_end = y_end / 8;
        let mut p = p_start;
        while p <= p_end {
            self.0 |= 1u8 << p;
            p += 1;
        }
    }

    /// Returns `true` if any page is marked dirty.
    pub const fn is_dirty(self) -> bool {
        self.0 != 0
    }

    /// Returns the raw page bitmask (bit `p` corresponds to page `p`).
    pub const fn mask(self) -> u8 {
        self.0
    }

    /// Clears a single page bit.
    pub fn clear_page(&mut self, page: u8) {
        if page < 8 {
            self.0 &= !(1u8 << page);
        }
    }

    /// Clears all dirty bits.
    pub fn clear(&mut self) {
        self.0 = 0;
    }

    /// Returns the current mask and resets it to zero.
    pub fn take(&mut self) -> u8 {
        let m = self.0;
        self.0 = 0;
        m
    }
}

/// Sets or clears pixel `(x, y)` in a page-major 1-bpp SSD1306 framebuffer.
///
/// Returns `false` without mutating `fb` if `(x, y)` is out of bounds or `fb.len() < size.buffer_len()`.
pub fn set_pixel(fb: &mut [u8], size: DisplaySize, x: u8, y: u8, on: bool) -> bool {
    if x >= size.width() || y >= size.height() || fb.len() < size.buffer_len() {
        return false;
    }
    let idx = (y as usize / 8) * (size.width() as usize) + (x as usize);
    let bit = 1u8 << (y & 7);
    if on {
        fb[idx] |= bit;
    } else {
        fb[idx] &= !bit;
    }
    true
}

/// Reads pixel `(x, y)` from a page-major 1-bpp SSD1306 framebuffer.
///
/// Returns `None` if `(x, y)` is out of bounds or `fb.len() < size.buffer_len()`.
pub fn get_pixel(fb: &[u8], size: DisplaySize, x: u8, y: u8) -> Option<bool> {
    if x >= size.width() || y >= size.height() || fb.len() < size.buffer_len() {
        return None;
    }
    let idx = (y as usize / 8) * (size.width() as usize) + (x as usize);
    Some((fb[idx] & (1u8 << (y & 7))) != 0)
}

/// Fills an entire 1-bpp framebuffer with either all lit (`true` = `0xFF`) or all dark (`false` = `0x00`).
pub fn fill_framebuffer(fb: &mut [u8], on: bool) {
    fb.fill(if on { 0xFF } else { 0x00 });
}

/// Generic Solomon Systech SSD1306 I2C OLED display driver.
#[derive(Debug)]
pub struct Ssd1306<I> {
    bus: I,
    address: u8,
    size: DisplaySize,
    addressing: AddressingMode,
}

impl<I> Ssd1306<I> {
    /// Creates a new driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8, size: DisplaySize) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            bus,
            address,
            size,
            addressing: AddressingMode::Horizontal,
        })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x3C`).
    pub const fn with_default_address(bus: I, size: DisplaySize) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
            size,
            addressing: AddressingMode::Horizontal,
        }
    }

    /// Returns the configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
    }

    /// Returns the configured panel geometry.
    pub const fn size(&self) -> DisplaySize {
        self.size
    }

    /// Returns the last configured addressing mode.
    pub const fn addressing_mode(&self) -> AddressingMode {
        self.addressing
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

    fn validate_window(
        &self,
        col_start: u8,
        col_end: u8,
        page_start: u8,
        page_end: u8,
        data_len: usize,
    ) -> Result<()> {
        if col_start > col_end
            || col_end >= self.size.width()
            || page_start > page_end
            || page_end >= self.size.pages()
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let cols = (col_end as usize) - (col_start as usize) + 1;
        let pages = (page_end as usize) - (page_start as usize) + 1;
        let expected = cols.checked_mul(pages).ok_or(Status::INVALID_ARGUMENT)?;
        if data_len != expected {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }

    fn validate_page_write(&self, page: u8, col_start: u8, data_len: usize) -> Result<()> {
        if page >= self.size.pages() || col_start >= self.size.width() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let end = (col_start as usize)
            .checked_add(data_len)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if end > (self.size.width() as usize) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }
}

const fn build_init_packet(config: DisplayConfig) -> [u8; 27] {
    let seg_cmd = if config.flip_horizontal {
        cmd::SEG_REMAP_NORMAL
    } else {
        cmd::SEG_REMAP_MIRROR
    };
    let com_cmd = if config.flip_vertical {
        cmd::COM_SCAN_INC
    } else {
        cmd::COM_SCAN_DEC
    };
    let polarity_cmd = if config.inverted {
        cmd::INVERT_DISPLAY
    } else {
        cmd::NORMAL_DISPLAY
    };
    [
        CTRL_CMD_STREAM,
        cmd::DISPLAY_OFF,
        cmd::SET_DISPLAY_CLOCK_DIV,
        0x80,
        cmd::SET_MULTIPLEX_RATIO,
        config.size.height() - 1,
        cmd::SET_DISPLAY_OFFSET,
        0x00,
        cmd::SET_START_LINE_BASE,
        cmd::CHARGE_PUMP,
        config.charge_pump.charge_pump_arg(),
        cmd::SET_MEMORY_ADDR_MODE,
        config.addressing as u8,
        seg_cmd,
        com_cmd,
        cmd::SET_COM_PINS,
        config.size.com_pins_value(),
        cmd::SET_CONTRAST,
        config.contrast,
        cmd::SET_PRECHARGE,
        config.charge_pump.precharge_arg(),
        cmd::SET_VCOMH_DESELECT,
        0x40,
        cmd::DISPLAY_ALL_ON_RESUME,
        polarity_cmd,
        cmd::DEACTIVATE_SCROLL,
        cmd::DISPLAY_ON,
    ]
}

const fn flip_packet(horizontal: bool, vertical: bool) -> [u8; 3] {
    let seg = if horizontal {
        cmd::SEG_REMAP_NORMAL
    } else {
        cmd::SEG_REMAP_MIRROR
    };
    let com = if vertical {
        cmd::COM_SCAN_INC
    } else {
        cmd::COM_SCAN_DEC
    };
    [CTRL_CMD_STREAM, seg, com]
}

impl<I: I2c> Ssd1306<I> {
    /// Initializes the SSD1306 controller in a single zero-allocation command transaction and turns
    /// the display on.
    pub fn init(&mut self, config: DisplayConfig) -> Result<()> {
        let pkt = build_init_packet(config);
        self.bus.write(self.address, &pkt).map_err(i2c_status)?;
        self.size = config.size;
        self.addressing = config.addressing;
        Ok(())
    }

    /// Turns the display panel on (`0xAF`) or off/sleep (`0xAE`).
    pub fn set_display_on(&mut self, on: bool) -> Result<()> {
        let op = if on {
            cmd::DISPLAY_ON
        } else {
            cmd::DISPLAY_OFF
        };
        self.write_cmd(&[op])
    }

    /// Sets the panel contrast register (`0x81`, `0x00..=0xFF`).
    pub fn set_contrast(&mut self, contrast: u8) -> Result<()> {
        self.write_cmd(&[cmd::SET_CONTRAST, contrast])
    }

    /// Switches between normal (`false`, `0xA6`) and inverted (`true`, `0xA7`) polarity.
    pub fn set_inverted(&mut self, inverted: bool) -> Result<()> {
        let op = if inverted {
            cmd::INVERT_DISPLAY
        } else {
            cmd::NORMAL_DISPLAY
        };
        self.write_cmd(&[op])
    }

    /// Forces all pixels ON (`true`, `0xA5`) or resumes displaying GDDRAM (`false`, `0xA4`).
    pub fn set_all_pixels_on(&mut self, all_on: bool) -> Result<()> {
        let op = if all_on {
            cmd::DISPLAY_ALL_ON
        } else {
            cmd::DISPLAY_ALL_ON_RESUME
        };
        self.write_cmd(&[op])
    }

    /// Configures horizontal segment remap and vertical COM scan direction.
    pub fn set_flip(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let pkt = flip_packet(horizontal, vertical);
        self.bus.write(self.address, &pkt).map_err(i2c_status)
    }

    /// Changes GDDRAM addressing mode (`0x20`).
    pub fn set_addressing_mode(&mut self, mode: AddressingMode) -> Result<()> {
        self.write_cmd(&[cmd::SET_MEMORY_ADDR_MODE, mode as u8])?;
        self.addressing = mode;
        Ok(())
    }

    /// Writes `data` into the rectangular GDDRAM window `[col_start..=col_end]` x
    /// `[page_start..=page_end]` (for Horizontal or Vertical addressing modes).
    ///
    /// Returns `INVALID_ARGUMENT` if coordinates are out of range or `data.len()` does not equal
    /// `(col_end - col_start + 1) * (page_end - page_start + 1)`.
    pub fn write_window(
        &mut self,
        col_start: u8,
        col_end: u8,
        page_start: u8,
        page_end: u8,
        data: &[u8],
    ) -> Result<()> {
        self.validate_window(col_start, col_end, page_start, page_end, data.len())?;
        let window_cmd = [
            CTRL_CMD_STREAM,
            cmd::SET_COLUMN_ADDR,
            col_start,
            col_end,
            cmd::SET_PAGE_ADDR,
            page_start,
            page_end,
        ];
        self.bus
            .write(self.address, &window_cmd)
            .map_err(i2c_status)?;
        self.write_data_chunks(data)
    }

    /// Writes a horizontal span `data` into a single 8-row `page` starting at `col_start`.
    ///
    /// Works in both [`AddressingMode::Page`] and Horizontal/Vertical modes.
    pub fn write_page(&mut self, page: u8, col_start: u8, data: &[u8]) -> Result<()> {
        self.validate_page_write(page, col_start, data.len())?;
        if data.is_empty() {
            return Ok(());
        }
        if self.addressing == AddressingMode::Page {
            let page_cmd = [
                CTRL_CMD_STREAM,
                cmd::SET_PAGE_START_BASE | page,
                cmd::SET_LOWER_COL_MASK | (col_start & 0x0F),
                cmd::SET_HIGHER_COL_MASK | (col_start >> 4),
            ];
            self.bus
                .write(self.address, &page_cmd)
                .map_err(i2c_status)?;
            self.write_data_chunks(data)
        } else {
            let col_end = (col_start as usize + data.len() - 1) as u8;
            self.write_window(col_start, col_end, page, page, data)
        }
    }

    /// Flushes a full page-major 1-bpp framebuffer (`1024` B for `128x64`, `512` B for `128x32`).
    pub fn write_framebuffer(&mut self, fb: &[u8]) -> Result<()> {
        if fb.len() != self.size.buffer_len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.addressing == AddressingMode::Page {
            let w = self.size.width() as usize;
            for page in 0..self.size.pages() {
                let start = (page as usize) * w;
                self.write_page(page, 0, &fb[start..start + w])?;
            }
            Ok(())
        } else {
            self.write_window(0, self.size.width() - 1, 0, self.size.pages() - 1, fb)
        }
    }

    /// Flushes only the pages marked dirty in `dirty`, clearing each page's dirty bit only after
    /// its I2C transfer succeeds.
    pub fn write_dirty_pages(&mut self, fb: &[u8], dirty: &mut DirtyPages) -> Result<()> {
        if fb.len() != self.size.buffer_len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mask = dirty.mask() & self.size.page_mask();
        let w = self.size.width() as usize;
        for page in 0..self.size.pages() {
            if (mask & (1u8 << page)) != 0 {
                let start = (page as usize) * w;
                self.write_page(page, 0, &fb[start..start + w])?;
                dirty.clear_page(page);
            }
        }
        Ok(())
    }

    /// Clears the entire panel GDDRAM to black without requiring a caller framebuffer.
    pub fn clear_display(&mut self) -> Result<()> {
        let zeros = [0u8; MAX_WIDTH];
        let w = self.size.width() as usize;
        for page in 0..self.size.pages() {
            self.write_page(page, 0, &zeros[..w])?;
        }
        Ok(())
    }

    fn write_cmd(&mut self, bytes: &[u8]) -> Result<()> {
        let mut pkt = [0u8; 8];
        if bytes.len() + 1 > pkt.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        pkt[0] = CTRL_CMD_STREAM;
        pkt[1..1 + bytes.len()].copy_from_slice(bytes);
        self.bus
            .write(self.address, &pkt[..1 + bytes.len()])
            .map_err(i2c_status)
    }

    fn write_data_chunks(&mut self, data: &[u8]) -> Result<()> {
        let mut pkt = [0u8; 1 + MAX_WIDTH];
        pkt[0] = CTRL_DATA_STREAM;
        for chunk in data.chunks(MAX_WIDTH) {
            pkt[1..1 + chunk.len()].copy_from_slice(chunk);
            self.bus
                .write(self.address, &pkt[..1 + chunk.len()])
                .map_err(i2c_status)?;
        }
        Ok(())
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Ssd1306<I> {
    /// Async twin of [`init`](Self::init).
    pub async fn init_async(&mut self, config: DisplayConfig) -> Result<()> {
        let pkt = build_init_packet(config);
        self.bus
            .write(self.address, &pkt)
            .await
            .map_err(i2c_status)?;
        self.size = config.size;
        self.addressing = config.addressing;
        Ok(())
    }

    /// Async twin of [`set_display_on`](Self::set_display_on).
    pub async fn set_display_on_async(&mut self, on: bool) -> Result<()> {
        let op = if on {
            cmd::DISPLAY_ON
        } else {
            cmd::DISPLAY_OFF
        };
        self.write_cmd_async(&[op]).await
    }

    /// Async twin of [`set_contrast`](Self::set_contrast).
    pub async fn set_contrast_async(&mut self, contrast: u8) -> Result<()> {
        self.write_cmd_async(&[cmd::SET_CONTRAST, contrast]).await
    }

    /// Async twin of [`set_inverted`](Self::set_inverted).
    pub async fn set_inverted_async(&mut self, inverted: bool) -> Result<()> {
        let op = if inverted {
            cmd::INVERT_DISPLAY
        } else {
            cmd::NORMAL_DISPLAY
        };
        self.write_cmd_async(&[op]).await
    }

    /// Async twin of [`set_all_pixels_on`](Self::set_all_pixels_on).
    pub async fn set_all_pixels_on_async(&mut self, all_on: bool) -> Result<()> {
        let op = if all_on {
            cmd::DISPLAY_ALL_ON
        } else {
            cmd::DISPLAY_ALL_ON_RESUME
        };
        self.write_cmd_async(&[op]).await
    }

    /// Async twin of [`set_flip`](Self::set_flip).
    pub async fn set_flip_async(&mut self, horizontal: bool, vertical: bool) -> Result<()> {
        let pkt = flip_packet(horizontal, vertical);
        self.bus.write(self.address, &pkt).await.map_err(i2c_status)
    }

    /// Async twin of [`set_addressing_mode`](Self::set_addressing_mode).
    pub async fn set_addressing_mode_async(&mut self, mode: AddressingMode) -> Result<()> {
        self.write_cmd_async(&[cmd::SET_MEMORY_ADDR_MODE, mode as u8])
            .await?;
        self.addressing = mode;
        Ok(())
    }

    /// Async twin of [`write_window`](Self::write_window).
    pub async fn write_window_async(
        &mut self,
        col_start: u8,
        col_end: u8,
        page_start: u8,
        page_end: u8,
        data: &[u8],
    ) -> Result<()> {
        self.validate_window(col_start, col_end, page_start, page_end, data.len())?;
        let window_cmd = [
            CTRL_CMD_STREAM,
            cmd::SET_COLUMN_ADDR,
            col_start,
            col_end,
            cmd::SET_PAGE_ADDR,
            page_start,
            page_end,
        ];
        self.bus
            .write(self.address, &window_cmd)
            .await
            .map_err(i2c_status)?;
        self.write_data_chunks_async(data).await
    }

    /// Async twin of [`write_page`](Self::write_page).
    pub async fn write_page_async(&mut self, page: u8, col_start: u8, data: &[u8]) -> Result<()> {
        self.validate_page_write(page, col_start, data.len())?;
        if data.is_empty() {
            return Ok(());
        }
        if self.addressing == AddressingMode::Page {
            let page_cmd = [
                CTRL_CMD_STREAM,
                cmd::SET_PAGE_START_BASE | page,
                cmd::SET_LOWER_COL_MASK | (col_start & 0x0F),
                cmd::SET_HIGHER_COL_MASK | (col_start >> 4),
            ];
            self.bus
                .write(self.address, &page_cmd)
                .await
                .map_err(i2c_status)?;
            self.write_data_chunks_async(data).await
        } else {
            let col_end = (col_start as usize + data.len() - 1) as u8;
            self.write_window_async(col_start, col_end, page, page, data)
                .await
        }
    }

    /// Async twin of [`write_framebuffer`](Self::write_framebuffer).
    pub async fn write_framebuffer_async(&mut self, fb: &[u8]) -> Result<()> {
        if fb.len() != self.size.buffer_len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.addressing == AddressingMode::Page {
            let w = self.size.width() as usize;
            for page in 0..self.size.pages() {
                let start = (page as usize) * w;
                self.write_page_async(page, 0, &fb[start..start + w])
                    .await?;
            }
            Ok(())
        } else {
            self.write_window_async(0, self.size.width() - 1, 0, self.size.pages() - 1, fb)
                .await
        }
    }

    /// Async twin of [`write_dirty_pages`](Self::write_dirty_pages).
    pub async fn write_dirty_pages_async(
        &mut self,
        fb: &[u8],
        dirty: &mut DirtyPages,
    ) -> Result<()> {
        if fb.len() != self.size.buffer_len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mask = dirty.mask() & self.size.page_mask();
        let w = self.size.width() as usize;
        for page in 0..self.size.pages() {
            if (mask & (1u8 << page)) != 0 {
                let start = (page as usize) * w;
                self.write_page_async(page, 0, &fb[start..start + w])
                    .await?;
                dirty.clear_page(page);
            }
        }
        Ok(())
    }

    /// Async twin of [`clear_display`](Self::clear_display).
    pub async fn clear_display_async(&mut self) -> Result<()> {
        let zeros = [0u8; MAX_WIDTH];
        let w = self.size.width() as usize;
        for page in 0..self.size.pages() {
            self.write_page_async(page, 0, &zeros[..w]).await?;
        }
        Ok(())
    }

    async fn write_cmd_async(&mut self, bytes: &[u8]) -> Result<()> {
        let mut pkt = [0u8; 8];
        if bytes.len() + 1 > pkt.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        pkt[0] = CTRL_CMD_STREAM;
        pkt[1..1 + bytes.len()].copy_from_slice(bytes);
        self.bus
            .write(self.address, &pkt[..1 + bytes.len()])
            .await
            .map_err(i2c_status)
    }

    async fn write_data_chunks_async(&mut self, data: &[u8]) -> Result<()> {
        let mut pkt = [0u8; 1 + MAX_WIDTH];
        pkt[0] = CTRL_DATA_STREAM;
        for chunk in data.chunks(MAX_WIDTH) {
            pkt[1..1 + chunk.len()].copy_from_slice(chunk);
            self.bus
                .write(self.address, &pkt[..1 + chunk.len()])
                .await
                .map_err(i2c_status)?;
        }
        Ok(())
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_and_dirty_page_helpers_match_ssd1306_layout() {
        let mut fb = [0u8; DisplaySize::Size128x64.buffer_len()];
        assert!(set_pixel(&mut fb, DisplaySize::Size128x64, 5, 10, true));
        assert_eq!(get_pixel(&fb, DisplaySize::Size128x64, 5, 10), Some(true));
        assert_eq!(fb[128 + 5], 1 << 2);

        // Out-of-bounds rejected cleanly without panicking.
        assert!(!set_pixel(&mut fb, DisplaySize::Size128x64, 128, 0, true));
        assert!(!set_pixel(&mut fb, DisplaySize::Size128x64, 0, 64, true));
        assert_eq!(get_pixel(&fb, DisplaySize::Size128x64, 0, 64), None);

        let mut dirty = DirtyPages::new();
        dirty.mark_rect(DisplaySize::Size128x64, 10, 7, 20, 10); // y = 7..=16 -> pages 0, 1, 2
        assert_eq!(dirty.mask(), 0b0000_0111);
        assert_eq!(dirty.take(), 0b0000_0111);
        assert!(!dirty.is_dirty());

        fill_framebuffer(&mut fb, true);
        assert!(fb.iter().all(|&b| b == 0xFF));
        fill_framebuffer(&mut fb, false);
        assert!(fb.iter().all(|&b| b == 0x00));
    }
}
