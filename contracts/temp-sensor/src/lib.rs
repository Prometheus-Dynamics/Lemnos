//! Generic zero-float, zero-allocation `#![no_std]` temperature sensor contract.
//!
//! [`TempSensor`] (and its opt-in `feature = "async"` [`AsyncTempSensor`] twin) lets bare-metal
//! firmware read die or ambient temperature polymorphically across RTCs, IMUs, power monitors,
//! and dedicated I2C/SPI thermometers (`ds3231`, `qmi8658`, `bmi088`, `ina2xx`, etc.) without
//! floating-point codegen or heap allocation.
//!
//! Temperatures are returned as signed integer hundredths of a degree Celsius (`temp_c_x100: i16`,
//! for example `2525` = `+25.25 °C`, `-400` = `-4.00 °C`, range `-327.68 °C..=+327.67 °C`).
//! Convenience helpers [`temp_c_x100_to_x10`] and [`TempSensor::read_temp_c_x10`] round to tenths
//! of a degree Celsius (`°C * 10`).

#![no_std]

pub use lemnos_core::{Result, Status};

/// Rounds a temperature in hundredths of a degree Celsius (`°C * 100`) to tenths of a degree
/// Celsius (`°C * 10`), half away from zero, using overflow-free 32-bit integer arithmetic.
pub const fn temp_c_x100_to_x10(temp_c_x100: i16) -> i16 {
    let v = temp_c_x100 as i32;
    if v >= 0 {
        ((v + 5) / 10) as i16
    } else {
        ((v - 5) / 10) as i16
    }
}

/// Generic zero-float, zero-allocation synchronous temperature sensor trait.
pub trait TempSensor {
    /// Reads the current temperature in hundredths of a degree Celsius (`2525` = `+25.25 °C`).
    ///
    /// Devices that share a driver family with variants lacking a temperature channel (for example
    /// INA226 / INA260 vs INA238) return `Err(Status::NOT_SUPPORTED)`.
    fn read_temp_c_x100(&mut self) -> Result<i16>;

    /// Reads the current temperature rounded to tenths of a degree Celsius (`253` = `+25.3 °C`).
    fn read_temp_c_x10(&mut self) -> Result<i16> {
        self.read_temp_c_x100().map(temp_c_x100_to_x10)
    }
}

impl<T: TempSensor + ?Sized> TempSensor for &mut T {
    fn read_temp_c_x100(&mut self) -> Result<i16> {
        (**self).read_temp_c_x100()
    }

    fn read_temp_c_x10(&mut self) -> Result<i16> {
        (**self).read_temp_c_x10()
    }
}

/// Async twin of [`TempSensor`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncTempSensor {
    /// Async counterpart to [`TempSensor::read_temp_c_x100`].
    async fn read_temp_c_x100_async(&mut self) -> Result<i16>;

    /// Async counterpart to [`TempSensor::read_temp_c_x10`].
    async fn read_temp_c_x10_async(&mut self) -> Result<i16> {
        self.read_temp_c_x100_async().await.map(temp_c_x100_to_x10)
    }
}

#[cfg(feature = "async")]
impl<T: AsyncTempSensor + ?Sized> AsyncTempSensor for &mut T {
    async fn read_temp_c_x100_async(&mut self) -> Result<i16> {
        (**self).read_temp_c_x100_async().await
    }

    async fn read_temp_c_x10_async(&mut self) -> Result<i16> {
        (**self).read_temp_c_x10_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyTemp(i16);

    impl TempSensor for DummyTemp {
        fn read_temp_c_x100(&mut self) -> Result<i16> {
            Ok(self.0)
        }
    }

    #[test]
    fn rounds_x100_to_x10_half_away_from_zero() {
        assert_eq!(temp_c_x100_to_x10(0), 0);
        assert_eq!(temp_c_x100_to_x10(2524), 252);
        assert_eq!(temp_c_x100_to_x10(2525), 253);
        assert_eq!(temp_c_x100_to_x10(-24), -2);
        assert_eq!(temp_c_x100_to_x10(-25), -3);
        assert_eq!(temp_c_x100_to_x10(i16::MAX), 3277);
        assert_eq!(temp_c_x100_to_x10(i16::MIN), -3277);
    }

    #[test]
    fn blanket_mut_ref_forwards_temp_sensor() {
        let mut dev = DummyTemp(2525);
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(2525));
        assert_eq!(sensor.read_temp_c_x10(), Ok(253));
    }
}
