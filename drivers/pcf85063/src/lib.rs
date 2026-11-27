//! Generic, board-agnostic NXP PCF85063A / PCF85063AT / PCF85063TP real-time clock (RTC) driver
//! over I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the RTC over an embedded-hal 1.0 [`I2c`] bus. Pull-ups, interrupt
//! routing and battery-backup circuitry belong to the board crate.
//!
//! Register addresses, BCD time encoding, `CTRL1.STOP` divider-chain hold during `set_time`,
//! software reset command (`0x58` to `CTRL1`), and the `SECONDS.OS` (bit 7) oscillator-stop
//! integrity flag follow the NXP PCF85063A datasheet (Rev. 7) and upstream Linux kernel v6.12
//! (`drivers/rtc/rtc-pcf85063.c`).

#![no_std]

use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C address of the PCF85063 family.
pub const DEFAULT_ADDRESS: u8 = 0x51;

/// `CTRL1` (`0x00`) flags and software reset command.
const CTRL1_CAP_SEL: u8 = 1 << 0;
const CTRL1_STOP: u8 = 1 << 5;
const CTRL1_EXT_TEST: u8 = 1 << 7;
const CTRL1_SOFTWARE_RESET: u8 = 0x58;

/// `SECONDS` (`0x04`) bit 7: oscillator-stop integrity flag (`1` = power loss / time unreliable).
const SECONDS_OS: u8 = 1 << 7;

/// NXP PCF85063 register addresses (PCF85063A datasheet and Linux v6.12 `rtc-pcf85063.c`).
pub mod reg {
    /// Control and status register 1 (`EXT_TEST`, `STOP`, `SR`, `12_24`, `CIE`, `CAP_SEL`).
    pub const CTRL1: u8 = 0x00;
    /// Control and status register 2 (`AIE`, `AF`, `MI`, `HMI`, `TF`, `COF`).
    pub const CTRL2: u8 = 0x01;
    /// Frequency offset calibration register.
    pub const OFFSET: u8 = 0x02;
    /// General-purpose 1-byte battery-backed RAM.
    pub const RAM_BYTE: u8 = 0x03;
    /// Seconds (`00..=59` BCD) and `OS` integrity flag (bit 7).
    pub const SECONDS: u8 = 0x04;
    /// Minutes (`00..=59` BCD).
    pub const MINUTES: u8 = 0x05;
    /// Hours (`00..=23` BCD in 24-hour mode).
    pub const HOURS: u8 = 0x06;
    /// Day of month (`01..=31` BCD).
    pub const DAYS: u8 = 0x07;
    /// Day of week (`0..=6`).
    pub const WEEKDAYS: u8 = 0x08;
    /// Month (`01..=12` BCD).
    pub const MONTHS: u8 = 0x09;
    /// Year offset from 2000 (`00..=99` BCD).
    pub const YEARS: u8 = 0x0A;
}

/// Crystal load capacitance selection (`CTRL1.CAP_SEL`, bit 0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LoadCapacitance {
    /// 7 pF internal load capacitance (`CAP_SEL = 0`, reset default).
    #[default]
    Pf7,
    /// 12.5 pF internal load capacitance (`CAP_SEL = 1`).
    Pf12_5,
}

/// Calendar date and 24-hour wall-clock time (`2000..=2099`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DateTime {
    /// Full year (`2000..=2099`).
    pub year: u16,
    /// Month (`1..=12`).
    pub month: u8,
    /// Day of month (`1..=31`).
    pub day: u8,
    /// Day of week (`0..=6`, user-defined epoch, typically `0` = Sunday).
    pub weekday: u8,
    /// Hour in 24-hour format (`0..=23`).
    pub hour: u8,
    /// Minute (`0..=59`).
    pub minute: u8,
    /// Second (`0..=59`).
    pub second: u8,
}

impl DateTime {
    /// Whether every field is within valid calendar and clock ranges (including leap years).
    pub const fn is_valid(&self) -> bool {
        if self.year < 2000 || self.year > 2099 {
            return false;
        }
        if self.month < 1 || self.month > 12 {
            return false;
        }
        let max_day = days_in_month(self.year, self.month);
        if self.day < 1 || self.day > max_day {
            return false;
        }
        self.weekday <= 6 && self.hour <= 23 && self.minute <= 59 && self.second <= 59
    }
}

/// Reading returned by [`Pcf85063::read_time_raw`]: decoded time plus the oscillator-stop flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeReading {
    /// Decoded calendar date and time.
    pub datetime: DateTime,
    /// `true` when `SECONDS.OS` (bit 7) is set, indicating clock integrity is not guaranteed
    /// (for example after a power loss before `set_time` has been called).
    pub oscillator_stopped: bool,
}

/// Generic NXP PCF85063A / PCF85063AT / PCF85063TP I2C RTC driver.
#[derive(Debug)]
pub struct Pcf85063<I> {
    bus: I,
    address: u8,
}

impl<I> Pcf85063<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Creates a driver at the standard PCF85063 address ([`DEFAULT_ADDRESS`] = `0x51`).
    pub const fn with_default_address(bus: I) -> Self {
        Self {
            bus,
            address: DEFAULT_ADDRESS,
        }
    }

    /// The configured 7-bit I2C address.
    pub const fn address(&self) -> u8 {
        self.address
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

impl<I: I2c> Pcf85063<I> {
    /// Issues a software reset by writing `0x58` to `CTRL1` (`0x00`).
    pub fn soft_reset(&mut self) -> Result<()> {
        self.write_reg(reg::CTRL1, CTRL1_SOFTWARE_RESET)
    }

    /// Configures the internal oscillator load capacitance (`CTRL1.CAP_SEL`).
    pub fn set_load_capacitance(&mut self, cap: LoadCapacitance) -> Result<()> {
        let cur = self.read_reg(reg::CTRL1)?;
        let next = match cap {
            LoadCapacitance::Pf7 => cur & !CTRL1_CAP_SEL,
            LoadCapacitance::Pf12_5 => cur | CTRL1_CAP_SEL,
        };
        self.write_reg(reg::CTRL1, next)
    }

    /// Checks whether the oscillator-stop integrity flag (`SECONDS` bit 7) is set.
    pub fn is_oscillator_stopped(&mut self) -> Result<bool> {
        Ok(self.read_reg(reg::SECONDS)? & SECONDS_OS != 0)
    }

    /// Reads all 7 time/date registers (`0x04..=0x0A`) in one burst and returns the decoded time
    /// alongside the `OS` oscillator-stop integrity flag.
    ///
    /// Returns `IO` if the chip returns malformed BCD digits or an out-of-range calendar date.
    pub fn read_time_raw(&mut self) -> Result<TimeReading> {
        let mut regs = [0u8; 7];
        self.read_burst(reg::SECONDS, &mut regs)?;

        let oscillator_stopped = regs[0] & SECONDS_OS != 0;
        let second = bcd_to_bin(regs[0] & 0x7F).ok_or(Status::IO)?;
        let minute = bcd_to_bin(regs[1] & 0x7F).ok_or(Status::IO)?;
        let hour = bcd_to_bin(regs[2] & 0x3F).ok_or(Status::IO)?;
        let day = bcd_to_bin(regs[3] & 0x3F).ok_or(Status::IO)?;
        let weekday = regs[4] & 0x07;
        let month = bcd_to_bin(regs[5] & 0x1F).ok_or(Status::IO)?;
        let year = 2000u16 + u16::from(bcd_to_bin(regs[6]).ok_or(Status::IO)?);

        let datetime = DateTime {
            year,
            month,
            day,
            weekday,
            hour,
            minute,
            second,
        };
        if !datetime.is_valid() {
            return Err(Status::IO);
        }
        Ok(TimeReading {
            datetime,
            oscillator_stopped,
        })
    }

    /// Reads the current date and time in one 7-byte burst, refusing with `INVALID_ARGUMENT` if
    /// the `OS` oscillator-stop flag indicates power loss (matching Linux `rtc-pcf85063.c`).
    pub fn read_time(&mut self) -> Result<DateTime> {
        let reading = self.read_time_raw()?;
        if reading.oscillator_stopped {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(reading.datetime)
    }

    /// Sets the RTC date and time in 24-hour BCD format and clears the `OS` integrity flag.
    ///
    /// Stops the divider chain (`CTRL1.STOP = 1`, `EXT_TEST = 0`), writes all 7 BCD registers in
    /// one burst (`0x04..=0x0A`), then restarts the clock (`CTRL1.STOP = 0`), per the NXP
    /// datasheet and Linux `rtc-pcf85063.c`.
    pub fn set_time(&mut self, dt: DateTime) -> Result<()> {
        if !dt.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }

        let ctrl1 = self.read_reg(reg::CTRL1)?;
        let stopped = (ctrl1 & !CTRL1_EXT_TEST) | CTRL1_STOP;
        self.write_reg(reg::CTRL1, stopped)?;

        let payload = [
            reg::SECONDS,
            bin_to_bcd(dt.second) & 0x7F, // clears OS flag (bit 7 = 0)
            bin_to_bcd(dt.minute),
            bin_to_bcd(dt.hour),
            bin_to_bcd(dt.day),
            dt.weekday & 0x07,
            bin_to_bcd(dt.month),
            bin_to_bcd((dt.year - 2000) as u8),
        ];
        self.bus.write(self.address, &payload).map_err(i2c_status)?;

        self.write_reg(reg::CTRL1, stopped & !CTRL1_STOP)
    }

    /// Reads the 1-byte general-purpose RAM register (`0x03`).
    pub fn read_ram(&mut self) -> Result<u8> {
        self.read_reg(reg::RAM_BYTE)
    }

    /// Writes the 1-byte general-purpose RAM register (`0x03`).
    pub fn write_ram(&mut self, value: u8) -> Result<()> {
        self.write_reg(reg::RAM_BYTE, value)
    }

    fn read_reg(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst(register, &mut out)?;
        Ok(out[0])
    }

    fn read_burst(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .map_err(i2c_status)
    }

    fn write_reg(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .map_err(i2c_status)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> Pcf85063<I> {
    /// Async twin of [`soft_reset`](Self::soft_reset).
    pub async fn soft_reset_async(&mut self) -> Result<()> {
        self.write_reg_async(reg::CTRL1, CTRL1_SOFTWARE_RESET).await
    }

    /// Async twin of [`set_load_capacitance`](Self::set_load_capacitance).
    pub async fn set_load_capacitance_async(&mut self, cap: LoadCapacitance) -> Result<()> {
        let cur = self.read_reg_async(reg::CTRL1).await?;
        let next = match cap {
            LoadCapacitance::Pf7 => cur & !CTRL1_CAP_SEL,
            LoadCapacitance::Pf12_5 => cur | CTRL1_CAP_SEL,
        };
        self.write_reg_async(reg::CTRL1, next).await
    }

    /// Async twin of [`is_oscillator_stopped`](Self::is_oscillator_stopped).
    pub async fn is_oscillator_stopped_async(&mut self) -> Result<bool> {
        Ok(self.read_reg_async(reg::SECONDS).await? & SECONDS_OS != 0)
    }

    /// Async twin of [`read_time_raw`](Self::read_time_raw).
    pub async fn read_time_raw_async(&mut self) -> Result<TimeReading> {
        let mut regs = [0u8; 7];
        self.read_burst_async(reg::SECONDS, &mut regs).await?;

        let oscillator_stopped = regs[0] & SECONDS_OS != 0;
        let second = bcd_to_bin(regs[0] & 0x7F).ok_or(Status::IO)?;
        let minute = bcd_to_bin(regs[1] & 0x7F).ok_or(Status::IO)?;
        let hour = bcd_to_bin(regs[2] & 0x3F).ok_or(Status::IO)?;
        let day = bcd_to_bin(regs[3] & 0x3F).ok_or(Status::IO)?;
        let weekday = regs[4] & 0x07;
        let month = bcd_to_bin(regs[5] & 0x1F).ok_or(Status::IO)?;
        let year = 2000u16 + u16::from(bcd_to_bin(regs[6]).ok_or(Status::IO)?);

        let datetime = DateTime {
            year,
            month,
            day,
            weekday,
            hour,
            minute,
            second,
        };
        if !datetime.is_valid() {
            return Err(Status::IO);
        }
        Ok(TimeReading {
            datetime,
            oscillator_stopped,
        })
    }

    /// Async twin of [`read_time`](Self::read_time).
    pub async fn read_time_async(&mut self) -> Result<DateTime> {
        let reading = self.read_time_raw_async().await?;
        if reading.oscillator_stopped {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(reading.datetime)
    }

    /// Async twin of [`set_time`](Self::set_time).
    pub async fn set_time_async(&mut self, dt: DateTime) -> Result<()> {
        if !dt.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }

        let ctrl1 = self.read_reg_async(reg::CTRL1).await?;
        let stopped = (ctrl1 & !CTRL1_EXT_TEST) | CTRL1_STOP;
        self.write_reg_async(reg::CTRL1, stopped).await?;

        let payload = [
            reg::SECONDS,
            bin_to_bcd(dt.second) & 0x7F,
            bin_to_bcd(dt.minute),
            bin_to_bcd(dt.hour),
            bin_to_bcd(dt.day),
            dt.weekday & 0x07,
            bin_to_bcd(dt.month),
            bin_to_bcd((dt.year - 2000) as u8),
        ];
        self.bus
            .write(self.address, &payload)
            .await
            .map_err(i2c_status)?;

        self.write_reg_async(reg::CTRL1, stopped & !CTRL1_STOP)
            .await
    }

    /// Async twin of [`read_ram`](Self::read_ram).
    pub async fn read_ram_async(&mut self) -> Result<u8> {
        self.read_reg_async(reg::RAM_BYTE).await
    }

    /// Async twin of [`write_ram`](Self::write_ram).
    pub async fn write_ram_async(&mut self, value: u8) -> Result<()> {
        self.write_reg_async(reg::RAM_BYTE, value).await
    }

    async fn read_reg_async(&mut self, register: u8) -> Result<u8> {
        let mut out = [0u8; 1];
        self.read_burst_async(register, &mut out).await?;
        Ok(out[0])
    }

    async fn read_burst_async(&mut self, start: u8, buf: &mut [u8]) -> Result<()> {
        self.bus
            .write_read(self.address, &[start], buf)
            .await
            .map_err(i2c_status)
    }

    async fn write_reg_async(&mut self, register: u8, value: u8) -> Result<()> {
        self.bus
            .write(self.address, &[register, value])
            .await
            .map_err(i2c_status)
    }
}

const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

const fn bin_to_bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

const fn bcd_to_bin(bcd: u8) -> Option<u8> {
    let hi = bcd >> 4;
    let lo = bcd & 0x0F;
    if hi > 9 || lo > 9 {
        None
    } else {
        Some(hi * 10 + lo)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}
