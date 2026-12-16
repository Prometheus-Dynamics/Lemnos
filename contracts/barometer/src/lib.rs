//! Generic zero-float, zero-allocation `#![no_std]` barometric pressure and temperature contract.
//!
//! [`Barometer`] (and its opt-in `feature = "async"` [`AsyncBarometer`] twin) lets bare-metal
//! firmware read compensated atmospheric pressure and die/ambient temperature polymorphically
//! across I2C/SPI barometers (`bmp390`, etc.) without floating-point codegen or heap allocation.
//!
//! Pressure is returned in whole pascals (`pressure_pa: u32`, e.g. `101_325` = `1013.25 hPa`)
//! and temperature in signed hundredths of a degree Celsius (`temp_c_x100: i16`, e.g. `2525` =
//! `+25.25 °C`).

#![no_std]

pub use lemnos_core::{Result, Status};

/// One coherent compensated barometric pressure and temperature reading in integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BaroSample {
    /// Compensated atmospheric pressure in pascals (`Pa`, e.g. `101_325` = `1013.25 hPa`).
    pub pressure_pa: u32,
    /// Compensated temperature in hundredths of a degree Celsius (`2525` = `+25.25 °C`).
    pub temp_c_x100: i16,
}

impl BaroSample {
    /// Pressure rounded to tenths of a hectopascal (`hPa * 10`, e.g. `10_133` = `1013.3 hPa`).
    pub const fn pressure_hpa_x10(self) -> u32 {
        self.pressure_pa.saturating_add(5) / 10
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

/// Generic zero-float, zero-allocation synchronous barometer trait.
pub trait Barometer {
    /// Reads one coherent compensated pressure + temperature sample.
    fn read_baro_fixed(&mut self) -> Result<BaroSample>;
}

impl<B: Barometer + ?Sized> Barometer for &mut B {
    fn read_baro_fixed(&mut self) -> Result<BaroSample> {
        (**self).read_baro_fixed()
    }
}

/// Async twin of [`Barometer`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncBarometer {
    /// Async counterpart to [`Barometer::read_baro_fixed`].
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample>;
}

#[cfg(feature = "async")]
impl<B: AsyncBarometer + ?Sized> AsyncBarometer for &mut B {
    async fn read_baro_fixed_async(&mut self) -> Result<BaroSample> {
        (**self).read_baro_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyBaro(BaroSample);

    impl Barometer for DummyBaro {
        fn read_baro_fixed(&mut self) -> Result<BaroSample> {
            Ok(self.0)
        }
    }

    #[test]
    fn helpers_and_blanket_mut_ref_work_without_floats() {
        let expected = BaroSample {
            pressure_pa: 101_325,
            temp_c_x100: 2525,
        };
        assert_eq!(expected.pressure_hpa_x10(), 10_133);
        assert_eq!(expected.temp_c_x10(), 253);
        assert_eq!(
            BaroSample {
                pressure_pa: 95_004,
                temp_c_x100: -125,
            }
            .temp_c_x10(),
            -13
        );

        let mut dev = DummyBaro(expected);
        let baro: &mut dyn Barometer = &mut dev;
        assert_eq!(baro.read_baro_fixed(), Ok(expected));
    }
}
