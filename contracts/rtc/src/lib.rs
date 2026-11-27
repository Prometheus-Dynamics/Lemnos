//! Generic zero-allocation `#![no_std]` real-time clock (RTC) contract.
//!
//! [`RtcClock`] (and its opt-in `feature = "async"` [`AsyncRtcClock`] twin) lets bare-metal
//! firmware read and set calendar time and check oscillator-stop integrity polymorphically across
//! I2C RTC drivers (`pcf85063`, `ds3231`, etc.) without heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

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

/// Whether `year` is a Gregorian leap year.
pub const fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

/// Number of days in `month` (`1..=12`) of `year`, or `0` for an invalid month.
pub const fn days_in_month(year: u16, month: u8) -> u8 {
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

/// Decodes a packed BCD byte (`0x00..=0x99`) into decimal (`0..=99`), returning `None` if either
/// nibble exceeds `9`.
pub const fn bcd_to_dec(bcd: u8) -> Option<u8> {
    let hi = bcd >> 4;
    let lo = bcd & 0x0F;
    if hi > 9 || lo > 9 {
        None
    } else {
        Some(hi * 10 + lo)
    }
}

/// Encodes a decimal value (`0..=99`) into packed BCD (`0x00..=0x99`), returning `None` if `> 99`.
pub const fn dec_to_bcd(dec: u8) -> Option<u8> {
    if dec > 99 {
        None
    } else {
        Some(((dec / 10) << 4) | (dec % 10))
    }
}

/// Generic zero-allocation synchronous real-time clock trait.
pub trait RtcClock {
    /// Reads the current calendar date and 24-hour time.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when the oscillator-stop flag is set and clock
    /// integrity is not guaranteed.
    fn read_time(&mut self) -> Result<DateTime>;

    /// Sets the calendar date and 24-hour time and clears the oscillator-stop flag.
    fn set_time(&mut self, dt: DateTime) -> Result<()>;

    /// Returns `true` if the oscillator has stopped (for example after battery/power loss) and
    /// time integrity is not guaranteed until [`set_time`](Self::set_time) runs.
    fn is_oscillator_stopped(&mut self) -> Result<bool>;
}

impl<R: RtcClock + ?Sized> RtcClock for &mut R {
    fn read_time(&mut self) -> Result<DateTime> {
        (**self).read_time()
    }

    fn set_time(&mut self, dt: DateTime) -> Result<()> {
        (**self).set_time(dt)
    }

    fn is_oscillator_stopped(&mut self) -> Result<bool> {
        (**self).is_oscillator_stopped()
    }
}

/// Async twin of [`RtcClock`] for interrupt- or DMA-driven I2C hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncRtcClock {
    /// Async counterpart to [`RtcClock::read_time`].
    async fn read_time_async(&mut self) -> Result<DateTime>;

    /// Async counterpart to [`RtcClock::set_time`].
    async fn set_time_async(&mut self, dt: DateTime) -> Result<()>;

    /// Async counterpart to [`RtcClock::is_oscillator_stopped`].
    async fn is_oscillator_stopped_async(&mut self) -> Result<bool>;
}

#[cfg(feature = "async")]
impl<R: AsyncRtcClock + ?Sized> AsyncRtcClock for &mut R {
    async fn read_time_async(&mut self) -> Result<DateTime> {
        (**self).read_time_async().await
    }

    async fn set_time_async(&mut self, dt: DateTime) -> Result<()> {
        (**self).set_time_async(dt).await
    }

    async fn is_oscillator_stopped_async(&mut self) -> Result<bool> {
        (**self).is_oscillator_stopped_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_calendar_dates_and_leap_years() {
        let leap = DateTime {
            year: 2024,
            month: 2,
            day: 29,
            weekday: 4,
            hour: 12,
            minute: 30,
            second: 0,
        };
        assert!(leap.is_valid());
        assert!(!DateTime { year: 2026, ..leap }.is_valid());
        assert!(!DateTime { year: 1999, ..leap }.is_valid());
        assert!(!DateTime { year: 2100, ..leap }.is_valid());
        assert!(!DateTime { weekday: 7, ..leap }.is_valid());
        assert!(!DateTime { hour: 24, ..leap }.is_valid());
    }

    #[test]
    fn bcd_round_trips_and_rejects_invalid_nibbles() {
        for v in 0..=99u8 {
            let bcd = dec_to_bcd(v).unwrap();
            assert_eq!(bcd_to_dec(bcd), Some(v));
        }
        assert_eq!(dec_to_bcd(100), None);
        assert_eq!(bcd_to_dec(0x0A), None);
        assert_eq!(bcd_to_dec(0xA0), None);
        assert_eq!(bcd_to_dec(0xFF), None);
    }
}
