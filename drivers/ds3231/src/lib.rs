//! Generic, board-agnostic Maxim / Analog Devices DS3231 temperature-compensated crystal
//! oscillator (TCXO) real-time clock driver over I2C (8-bit register addresses).
//!
//! Status: `untested on board`.
//!
//! The driver speaks only to the RTC over an embedded-hal 1.0 [`I2c`] bus (and optional
//! `embedded-hal-async` under `feature = "async"`). Pull-ups, square-wave / interrupt routing,
//! and battery-backup wiring belong to the board crate.
//!
//! Register addresses (`0x00..=0x06` BCD calendar/clock, `0x0E` control, `0x0F` status with `OSF`
//! bit 7, `0x10` aging offset, `0x11..=0x12` signed 0.25 °C die temperature), 12/24-hour decoding,
//! and `STATUS.OSF` handling follow the Maxim DS3231 datasheet (Rev. 10) and upstream Linux
//! kernel v6.12 (`drivers/rtc/rtc-ds1307.c`).

#![no_std]

use lemnos_contract_rtc::{bcd_to_dec, dec_to_bcd};
use lemnos_core::status_of;
use lemnos_hal::ErrorKind;
use lemnos_hal::i2c::I2c;

#[cfg(feature = "async")]
pub use lemnos_contract_rtc::AsyncRtcClock;
pub use lemnos_contract_rtc::{DateTime, RtcClock};
#[cfg(feature = "async")]
pub use lemnos_contract_temp_sensor::AsyncTempSensor;
pub use lemnos_contract_temp_sensor::TempSensor;
pub use lemnos_core::{Result, Status};

/// Fixed 7-bit I2C address of the DS3231.
pub const DEFAULT_ADDRESS: u8 = 0x68;

/// `HOURS` (`0x02`) bit flags.
const HOURS_12H_MODE: u8 = 1 << 6;
const HOURS_PM_FLAG: u8 = 1 << 5;

/// `CONTROL` (`0x0E`) bit flags.
const CTRL_EOSC: u8 = 1 << 7;
const CTRL_CONV: u8 = 1 << 5;

/// `STATUS` (`0x0F`) bit flags.
const STATUS_OSF: u8 = 1 << 7;
const STATUS_EN32KHZ: u8 = 1 << 3;
const STATUS_BSY: u8 = 1 << 2;

/// Maxim DS3231 8-bit register addresses (DS3231 datasheet Rev. 10).
pub mod reg {
    /// Seconds (`00..=59` BCD).
    pub const SECONDS: u8 = 0x00;
    /// Minutes (`00..=59` BCD).
    pub const MINUTES: u8 = 0x01;
    /// Hours (`00..=23` BCD in 24-hour mode; bit 6 = 12/24h select).
    pub const HOURS: u8 = 0x02;
    /// Day of week (`1..=7`, mapped to `DateTime::weekday` `0..=6`).
    pub const DAY: u8 = 0x03;
    /// Day of month (`01..=31` BCD).
    pub const DATE: u8 = 0x04;
    /// Month (`01..=12` BCD in bits `[4:0]`) and century flag (bit 7).
    pub const MONTH_CENTURY: u8 = 0x05;
    /// Year offset from 2000 (`00..=99` BCD).
    pub const YEAR: u8 = 0x06;
    /// Control register (`EOSC`, `BBSQW`, `CONV`, `RS2:RS1`, `INTCN`, `A2IE`, `A1IE`).
    pub const CONTROL: u8 = 0x0E;
    /// Control/Status register (`OSF`, `EN32KHZ`, `BSY`, `A2F`, `A1F`).
    pub const STATUS: u8 = 0x0F;
    /// Signed 8-bit oscillator aging offset trim (`i8`).
    pub const AGING_OFFSET: u8 = 0x10;
    /// Die temperature integer part (two's-complement `i8` °C).
    pub const TEMP_MSB: u8 = 0x11;
    /// Die temperature fractional part (bits `[7:6]` in `0.25 °C` steps).
    pub const TEMP_LSB: u8 = 0x12;
}

/// Reading returned by [`Ds3231::read_time_raw`]: decoded time plus the oscillator-stop flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeReading {
    /// Decoded calendar date and time.
    pub datetime: DateTime,
    /// `true` when `STATUS.OSF` (bit 7) is set, indicating clock integrity is not guaranteed
    /// (for example after power loss before `set_time` has been called).
    pub oscillator_stopped: bool,
}

/// Decodes raw DS3231 temperature registers `[TEMP_MSB, TEMP_LSB]` into signed quarter-degrees
/// Celsius (`1` = `0.25 °C`, exact two's-complement). Zero float.
pub const fn decode_temp_quarter_c(msb: u8, lsb: u8) -> i16 {
    i16::from_be_bytes([msb, lsb]) >> 6
}

/// Decodes raw DS3231 temperature registers `[TEMP_MSB, TEMP_LSB]` into exact hundredths of a
/// degree Celsius (`2525` = `+25.25 °C`, `-25` = `-0.25 °C`). Zero float.
pub const fn decode_temp_c_x100(msb: u8, lsb: u8) -> i16 {
    decode_temp_quarter_c(msb, lsb) * 25
}

/// Decodes raw DS3231 temperature registers `[TEMP_MSB, TEMP_LSB]` into rounded tenths of a
/// degree Celsius (`253` = `+25.3 °C`, `-3` = `-0.3 °C`). Zero float.
pub const fn decode_temp_c_x10(msb: u8, lsb: u8) -> i16 {
    let c100 = decode_temp_c_x100(msb, lsb);
    if c100 >= 0 {
        (c100 + 5) / 10
    } else {
        (c100 - 5) / 10
    }
}

/// Generic Maxim DS3231 TCXO I2C RTC driver.
#[derive(Debug)]
pub struct Ds3231<I> {
    bus: I,
    address: u8,
}

impl<I> Ds3231<I> {
    /// Creates a driver on `bus` at 7-bit I2C `address` without touching hardware yet.
    ///
    /// Returns `INVALID_ARGUMENT` if `address` is outside `0x08..=0x77`.
    pub fn new(bus: I, address: u8) -> Result<Self> {
        if !(0x08..=0x77).contains(&address) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self { bus, address })
    }

    /// Creates a driver at [`DEFAULT_ADDRESS`] (`0x68`).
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

    fn decode_time_regs(raw: [u8; 7]) -> Result<DateTime> {
        let second = bcd_to_dec(raw[0] & 0x7F).ok_or(Status::IO)?;
        let minute = bcd_to_dec(raw[1] & 0x7F).ok_or(Status::IO)?;
        let hour = decode_hours(raw[2]).ok_or(Status::IO)?;
        let ds_day = raw[3] & 0x07;
        if !(1..=7).contains(&ds_day) {
            return Err(Status::IO);
        }
        let weekday = ds_day - 1;
        let day = bcd_to_dec(raw[4] & 0x3F).ok_or(Status::IO)?;
        let month = bcd_to_dec(raw[5] & 0x1F).ok_or(Status::IO)?;
        let year_off = bcd_to_dec(raw[6]).ok_or(Status::IO)?;

        let dt = DateTime {
            year: 2000 + u16::from(year_off),
            month,
            day,
            weekday,
            hour,
            minute,
            second,
        };
        if !dt.is_valid() {
            return Err(Status::IO);
        }
        Ok(dt)
    }

    fn encode_time_payload(dt: DateTime) -> Result<[u8; 8]> {
        if !dt.is_valid() {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok([
            reg::SECONDS,
            dec_to_bcd(dt.second).ok_or(Status::INVALID_ARGUMENT)?,
            dec_to_bcd(dt.minute).ok_or(Status::INVALID_ARGUMENT)?,
            // Bit 6 = 0 selects 24-hour mode.
            dec_to_bcd(dt.hour).ok_or(Status::INVALID_ARGUMENT)? & 0x3F,
            // DS3231 DAY register is 1..=7; contract weekday is 0..=6.
            (dt.weekday + 1) & 0x07,
            dec_to_bcd(dt.day).ok_or(Status::INVALID_ARGUMENT)?,
            dec_to_bcd(dt.month).ok_or(Status::INVALID_ARGUMENT)?,
            dec_to_bcd((dt.year - 2000) as u8).ok_or(Status::INVALID_ARGUMENT)?,
        ])
    }
}

impl<I: I2c> Ds3231<I> {
    /// Returns `true` when `STATUS.OSF` (bit 7) is set (clock integrity not guaranteed).
    pub fn is_oscillator_stopped(&mut self) -> Result<bool> {
        Ok(self.read_reg(reg::STATUS)? & STATUS_OSF != 0)
    }

    /// Reads the calendar/clock registers (`0x00..=0x06`) and `STATUS.OSF` (`0x0F`).
    pub fn read_time_raw(&mut self) -> Result<TimeReading> {
        let mut raw = [0u8; 7];
        self.read_burst(reg::SECONDS, &mut raw)?;
        let status = self.read_reg(reg::STATUS)?;
        let datetime = Self::decode_time_regs(raw)?;
        Ok(TimeReading {
            datetime,
            oscillator_stopped: status & STATUS_OSF != 0,
        })
    }

    /// Reads the current calendar date and time, returning `INVALID_ARGUMENT` if `STATUS.OSF` is
    /// set (time not trusted until [`set_time`](Self::set_time) is called).
    pub fn read_time(&mut self) -> Result<DateTime> {
        let reading = self.read_time_raw()?;
        if reading.oscillator_stopped {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(reading.datetime)
    }

    /// Sets the calendar date and 24-hour time in a single burst write, enables the oscillator
    /// (`CONTROL.EOSC = 0`), and clears `STATUS.OSF`.
    pub fn set_time(&mut self, dt: DateTime) -> Result<()> {
        let payload = Self::encode_time_payload(dt)?;
        self.bus.write(self.address, &payload).map_err(i2c_status)?;

        let ctrl = self.read_reg(reg::CONTROL)?;
        if ctrl & CTRL_EOSC != 0 {
            self.write_reg(reg::CONTROL, ctrl & !CTRL_EOSC)?;
        }

        let status = self.read_reg(reg::STATUS)?;
        if status & STATUS_OSF != 0 {
            self.write_reg(reg::STATUS, status & !STATUS_OSF)?;
        }
        Ok(())
    }

    /// Reads the TCXO die temperature in exact hundredths of a degree Celsius (`0.25 °C` steps,
    /// e.g. `2525` = `+25.25 °C`, `-25` = `-0.25 °C`). Zero float.
    pub fn read_temp_c_x100(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::TEMP_MSB, &mut buf)?;
        Ok(decode_temp_c_x100(buf[0], buf[1]))
    }

    /// Reads the TCXO die temperature in rounded tenths of a degree Celsius (`253` = `+25.3 °C`,
    /// `-3` = `-0.3 °C`). Zero float.
    pub fn read_temp_c_x10(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst(reg::TEMP_MSB, &mut buf)?;
        Ok(decode_temp_c_x10(buf[0], buf[1]))
    }

    /// Triggers an immediate temperature conversion (`CONTROL.CONV = 1`) unless `STATUS.BSY` is
    /// already active (returns `BUSY` when a conversion is in flight).
    pub fn trigger_temp_conversion(&mut self) -> Result<()> {
        if self.read_reg(reg::STATUS)? & STATUS_BSY != 0 {
            return Err(Status::BUSY);
        }
        let ctrl = self.read_reg(reg::CONTROL)?;
        self.write_reg(reg::CONTROL, ctrl | CTRL_CONV)
    }

    /// Enables or disables the 32 kHz square-wave output (`STATUS.EN32KHZ`, bit 3).
    pub fn set_32khz_output(&mut self, enabled: bool) -> Result<()> {
        let status = self.read_reg(reg::STATUS)?;
        let next = if enabled {
            status | STATUS_EN32KHZ
        } else {
            status & !STATUS_EN32KHZ
        };
        self.write_reg(reg::STATUS, next)
    }

    /// Reads the signed oscillator aging offset trim (`0x10`).
    pub fn aging_offset(&mut self) -> Result<i8> {
        Ok(self.read_reg(reg::AGING_OFFSET)? as i8)
    }

    /// Writes the signed oscillator aging offset trim (`0x10`).
    pub fn set_aging_offset(&mut self, offset: i8) -> Result<()> {
        self.write_reg(reg::AGING_OFFSET, offset as u8)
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
impl<I: lemnos_hal::asynch::i2c::I2c> Ds3231<I> {
    /// Async twin of [`is_oscillator_stopped`](Self::is_oscillator_stopped).
    pub async fn is_oscillator_stopped_async(&mut self) -> Result<bool> {
        Ok(self.read_reg_async(reg::STATUS).await? & STATUS_OSF != 0)
    }

    /// Async twin of [`read_time_raw`](Self::read_time_raw).
    pub async fn read_time_raw_async(&mut self) -> Result<TimeReading> {
        let mut raw = [0u8; 7];
        self.read_burst_async(reg::SECONDS, &mut raw).await?;
        let status = self.read_reg_async(reg::STATUS).await?;
        let datetime = Self::decode_time_regs(raw)?;
        Ok(TimeReading {
            datetime,
            oscillator_stopped: status & STATUS_OSF != 0,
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
        let payload = Self::encode_time_payload(dt)?;
        self.bus
            .write(self.address, &payload)
            .await
            .map_err(i2c_status)?;

        let ctrl = self.read_reg_async(reg::CONTROL).await?;
        if ctrl & CTRL_EOSC != 0 {
            self.write_reg_async(reg::CONTROL, ctrl & !CTRL_EOSC)
                .await?;
        }

        let status = self.read_reg_async(reg::STATUS).await?;
        if status & STATUS_OSF != 0 {
            self.write_reg_async(reg::STATUS, status & !STATUS_OSF)
                .await?;
        }
        Ok(())
    }

    /// Async twin of [`read_temp_c_x100`](Self::read_temp_c_x100).
    pub async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::TEMP_MSB, &mut buf).await?;
        Ok(decode_temp_c_x100(buf[0], buf[1]))
    }

    /// Async twin of [`read_temp_c_x10`](Self::read_temp_c_x10).
    pub async fn read_temp_c_x10_async(&mut self) -> Result<i16> {
        let mut buf = [0u8; 2];
        self.read_burst_async(reg::TEMP_MSB, &mut buf).await?;
        Ok(decode_temp_c_x10(buf[0], buf[1]))
    }

    /// Async twin of [`trigger_temp_conversion`](Self::trigger_temp_conversion).
    pub async fn trigger_temp_conversion_async(&mut self) -> Result<()> {
        if self.read_reg_async(reg::STATUS).await? & STATUS_BSY != 0 {
            return Err(Status::BUSY);
        }
        let ctrl = self.read_reg_async(reg::CONTROL).await?;
        self.write_reg_async(reg::CONTROL, ctrl | CTRL_CONV).await
    }

    /// Async twin of [`set_32khz_output`](Self::set_32khz_output).
    pub async fn set_32khz_output_async(&mut self, enabled: bool) -> Result<()> {
        let status = self.read_reg_async(reg::STATUS).await?;
        let next = if enabled {
            status | STATUS_EN32KHZ
        } else {
            status & !STATUS_EN32KHZ
        };
        self.write_reg_async(reg::STATUS, next).await
    }

    /// Async twin of [`aging_offset`](Self::aging_offset).
    pub async fn aging_offset_async(&mut self) -> Result<i8> {
        Ok(self.read_reg_async(reg::AGING_OFFSET).await? as i8)
    }

    /// Async twin of [`set_aging_offset`](Self::set_aging_offset).
    pub async fn set_aging_offset_async(&mut self, offset: i8) -> Result<()> {
        self.write_reg_async(reg::AGING_OFFSET, offset as u8).await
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

impl<I: I2c> RtcClock for Ds3231<I> {
    fn read_time(&mut self) -> Result<DateTime> {
        Ds3231::read_time(self)
    }

    fn set_time(&mut self, dt: DateTime) -> Result<()> {
        Ds3231::set_time(self, dt)
    }

    fn is_oscillator_stopped(&mut self) -> Result<bool> {
        Ds3231::is_oscillator_stopped(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncRtcClock for Ds3231<I> {
    async fn read_time_async(&mut self) -> Result<DateTime> {
        Ds3231::read_time_async(self).await
    }

    async fn set_time_async(&mut self, dt: DateTime) -> Result<()> {
        Ds3231::set_time_async(self, dt).await
    }

    async fn is_oscillator_stopped_async(&mut self) -> Result<bool> {
        Ds3231::is_oscillator_stopped_async(self).await
    }
}

const fn decode_hours(raw: u8) -> Option<u8> {
    if raw & HOURS_12H_MODE != 0 {
        let Some(h12) = bcd_to_dec(raw & 0x1F) else {
            return None;
        };
        if h12 < 1 || h12 > 12 {
            return None;
        }
        let pm = raw & HOURS_PM_FLAG != 0;
        Some(match (h12, pm) {
            (12, false) => 0,
            (12, true) => 12,
            (h, false) => h,
            (h, true) => h + 12,
        })
    } else {
        bcd_to_dec(raw & 0x3F)
    }
}

fn i2c_status<E: lemnos_hal::i2c::Error>(err: E) -> Status {
    status_of(ErrorKind::from_i2c(err.kind()))
}

impl<I: I2c> TempSensor for Ds3231<I> {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        Ds3231::read_temp_c_x100(self)
    }
}

#[cfg(feature = "async")]
impl<I: lemnos_hal::asynch::i2c::I2c> AsyncTempSensor for Ds3231<I> {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        Ds3231::read_temp_c_x100_async(self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_positive_zero_and_negative_quarter_c_temperatures() {
        // +25.25 °C -> MSB = 0x19, LSB = 0x40
        assert_eq!(decode_temp_quarter_c(0x19, 0x40), 101);
        assert_eq!(decode_temp_c_x100(0x19, 0x40), 2525);
        assert_eq!(decode_temp_c_x10(0x19, 0x40), 253);

        // +0.00 °C -> MSB = 0x00, LSB = 0x00
        assert_eq!(decode_temp_c_x100(0x00, 0x00), 0);
        assert_eq!(decode_temp_c_x10(0x00, 0x00), 0);

        // -0.25 °C -> MSB = 0xFF, LSB = 0xC0
        assert_eq!(decode_temp_quarter_c(0xFF, 0xC0), -1);
        assert_eq!(decode_temp_c_x100(0xFF, 0xC0), -25);
        assert_eq!(decode_temp_c_x10(0xFF, 0xC0), -3);

        // -25.25 °C -> MSB = 0xE6, LSB = 0xC0
        assert_eq!(decode_temp_quarter_c(0xE6, 0xC0), -101);
        assert_eq!(decode_temp_c_x100(0xE6, 0xC0), -2525);
        assert_eq!(decode_temp_c_x10(0xE6, 0xC0), -253);

        // -25.00 °C -> MSB = 0xE7, LSB = 0x00
        assert_eq!(decode_temp_c_x100(0xE7, 0x00), -2500);
        assert_eq!(decode_temp_c_x10(0xE7, 0x00), -250);
    }

    #[test]
    fn decodes_12_hour_and_24_hour_clock_registers() {
        assert_eq!(decode_hours(0x00), Some(0));
        assert_eq!(decode_hours(0x23), Some(23));
        // 12:xx AM -> 00:xx
        assert_eq!(decode_hours(HOURS_12H_MODE | 0x12), Some(0));
        // 12:xx PM -> 12:xx
        assert_eq!(
            decode_hours(HOURS_12H_MODE | HOURS_PM_FLAG | 0x12),
            Some(12)
        );
        // 07:xx PM -> 19:xx
        assert_eq!(
            decode_hours(HOURS_12H_MODE | HOURS_PM_FLAG | 0x07),
            Some(19)
        );
        // Invalid 12-hour value 0x00
        assert_eq!(decode_hours(HOURS_12H_MODE), None);
    }
}
