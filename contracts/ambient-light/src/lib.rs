//! Generic zero-float, zero-allocation `#![no_std]` ambient light (illuminance) sensor contract.
//!
//! Separate from `lemnos-contract-light` (the daemon LED strip/ring output contract),
//! [`AmbientLight`] (and its opt-in `feature = "async"` [`AsyncAmbientLight`] twin) lets
//! bare-metal firmware read illuminance in integer millilux (`mlux`) polymorphically across
//! I2C/SPI light sensors (`veml7700`, etc.) without floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// One illuminance reading in integer millilux (`mlux`, `1_000 mlux = 1 lux`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LightSample {
    /// Ambient illuminance in millilux (`u32`, up to `4.29e6 lux` at `0.001 lux` resolution).
    pub millilux: u32,
    /// Optional raw broadband white-channel ADC count, when supported by the sensor.
    pub white_raw: Option<u16>,
}

impl LightSample {
    /// Illuminance rounded to whole lux (`lux`, pure integer).
    pub const fn lux(self) -> u32 {
        self.millilux.saturating_add(500) / 1_000
    }

    /// Illuminance rounded to tenths of a lux (`lux * 10`, pure integer).
    pub const fn lux_x10(self) -> u32 {
        self.millilux.saturating_add(50) / 100
    }
}

/// Generic zero-float, zero-allocation synchronous ambient light sensor trait.
pub trait AmbientLight {
    /// Reads one illuminance sample.
    fn read_light_fixed(&mut self) -> Result<LightSample>;

    /// Convenience helper returning illuminance directly in millilux (`mlux`).
    fn read_millilux(&mut self) -> Result<u32> {
        self.read_light_fixed().map(|s| s.millilux)
    }
}

impl<L: AmbientLight + ?Sized> AmbientLight for &mut L {
    fn read_light_fixed(&mut self) -> Result<LightSample> {
        (**self).read_light_fixed()
    }

    fn read_millilux(&mut self) -> Result<u32> {
        (**self).read_millilux()
    }
}

/// Async twin of [`AmbientLight`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncAmbientLight {
    /// Async counterpart to [`AmbientLight::read_light_fixed`].
    async fn read_light_fixed_async(&mut self) -> Result<LightSample>;

    /// Async counterpart to [`AmbientLight::read_millilux`].
    async fn read_millilux_async(&mut self) -> Result<u32> {
        self.read_light_fixed_async().await.map(|s| s.millilux)
    }
}

#[cfg(feature = "async")]
impl<L: AsyncAmbientLight + ?Sized> AsyncAmbientLight for &mut L {
    async fn read_light_fixed_async(&mut self) -> Result<LightSample> {
        (**self).read_light_fixed_async().await
    }

    async fn read_millilux_async(&mut self) -> Result<u32> {
        (**self).read_millilux_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyAls(LightSample);

    impl AmbientLight for DummyAls {
        fn read_light_fixed(&mut self) -> Result<LightSample> {
            Ok(self.0)
        }
    }

    #[test]
    fn helpers_and_blanket_mut_ref_work_without_floats() {
        let expected = LightSample {
            millilux: 12_360,
            white_raw: Some(420),
        };
        assert_eq!(expected.lux(), 12);
        assert_eq!(expected.lux_x10(), 124);

        let mut dev = DummyAls(expected);
        let sensor: &mut dyn AmbientLight = &mut dev;
        assert_eq!(sensor.read_light_fixed(), Ok(expected));
        assert_eq!(sensor.read_millilux(), Ok(12_360));
    }
}
