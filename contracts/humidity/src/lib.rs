//! Generic zero-float, zero-allocation `#![no_std]` relative humidity and temperature contract.
//!
//! [`HumiditySensor`] (and its opt-in `feature = "async"` [`AsyncHumiditySensor`] twin) lets
//! bare-metal firmware read relative humidity and ambient temperature polymorphically across
//! I2C/SPI hygrometers (`sht3x`, etc.) without floating-point codegen or heap allocation.
//!
//! Relative humidity is returned in hundredths of a percent (`rh_pct_x100: u16`, `0..=10_000`,
//! e.g. `5025` = `50.25% RH`) and temperature in signed hundredths of a degree Celsius
//! (`temp_c_x100: i16`, e.g. `2525` = `+25.25 °C`).

#![no_std]

pub use lemnos_core::{Result, Status};

/// One coherent relative humidity and temperature reading in integer fixed-point units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HumiditySample {
    /// Relative humidity in hundredths of a percent (`0..=10_000`, where `10_000` = `100.00% RH`).
    pub rh_pct_x100: u16,
    /// Ambient temperature in hundredths of a degree Celsius (`2525` = `+25.25 °C`).
    pub temp_c_x100: i16,
}

impl HumiditySample {
    /// Relative humidity rounded to tenths of a percent (`0..=1_000`, e.g. `503` = `50.3% RH`).
    pub const fn rh_pct_x10(self) -> u16 {
        ((self.rh_pct_x100 as u32 + 5) / 10) as u16
    }

    /// Temperature rounded to tenths of a degree Celsius (`°C * 10`, e.g. `253` = `+25.3 °C`).
    pub const fn temp_c_x10(self) -> i16 {
        let v = self.temp_c_x100 as i32;
        if v >= 0 {
            ((v + 5) / 10) as i16
        } else {
            ((v - 5) / 10) as i16
        }
    }
}

/// Generic zero-float, zero-allocation synchronous humidity + temperature sensor trait.
pub trait HumiditySensor {
    /// Reads one coherent relative humidity and temperature sample.
    fn read_humidity_fixed(&mut self) -> Result<HumiditySample>;
}

impl<H: HumiditySensor + ?Sized> HumiditySensor for &mut H {
    fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
        (**self).read_humidity_fixed()
    }
}

/// Async twin of [`HumiditySensor`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncHumiditySensor {
    /// Async counterpart to [`HumiditySensor::read_humidity_fixed`].
    async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample>;
}

#[cfg(feature = "async")]
impl<H: AsyncHumiditySensor + ?Sized> AsyncHumiditySensor for &mut H {
    async fn read_humidity_fixed_async(&mut self) -> Result<HumiditySample> {
        (**self).read_humidity_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyHum(HumiditySample);

    impl HumiditySensor for DummyHum {
        fn read_humidity_fixed(&mut self) -> Result<HumiditySample> {
            Ok(self.0)
        }
    }

    #[test]
    fn helpers_and_blanket_mut_ref_work_without_floats() {
        let expected = HumiditySample {
            rh_pct_x100: 5025,
            temp_c_x100: 2525,
        };
        assert_eq!(expected.rh_pct_x10(), 503);
        assert_eq!(expected.temp_c_x10(), 253);
        assert_eq!(
            HumiditySample {
                rh_pct_x100: 10_000,
                temp_c_x100: -125,
            }
            .temp_c_x10(),
            -13
        );

        let mut dev = DummyHum(expected);
        let sensor: &mut dyn HumiditySensor = &mut dev;
        assert_eq!(sensor.read_humidity_fixed(), Ok(expected));
    }
}
