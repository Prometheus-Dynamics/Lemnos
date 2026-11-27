//! Generic zero-float, zero-allocation `#![no_std]` analog-to-digital converter (ADC) contract.
//!
//! [`AdcChannel`] (and its opt-in `feature = "async"` [`AsyncAdcChannel`] twin) lets bare-metal
//! firmware read raw signed ADC codes and integer microvolt/millivolt values polymorphically
//! across external I2C/SPI ADCs (`ads1115`, etc.) without floating-point codegen or heap
//! allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// One ADC conversion result with both raw signed code and scaled integer voltage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AdcSample {
    /// Raw signed ADC conversion code (supports single-ended and differential channels).
    pub raw: i32,
    /// Scaled input voltage in signed microvolts (`uV`, e.g. `3_300_000` = `+3.300 V`).
    pub voltage_uv: i32,
}

impl AdcSample {
    /// Input voltage rounded to signed whole millivolts (`mV`, pure integer).
    pub const fn voltage_mv(self) -> i32 {
        if self.voltage_uv >= 0 {
            self.voltage_uv.saturating_add(500) / 1_000
        } else {
            self.voltage_uv.saturating_sub(500) / 1_000
        }
    }
}

/// Generic zero-float, zero-allocation synchronous multi-channel ADC trait.
pub trait AdcChannel {
    /// Reads one sample from zero-based input `channel`.
    ///
    /// Implementations must return `Status::INVALID_ARGUMENT` if `channel >= channel_count()`.
    fn read_adc_fixed(&mut self, channel: u8) -> Result<AdcSample>;

    /// Convenience helper returning the rounded voltage in signed millivolts (`mV`).
    fn read_mv(&mut self, channel: u8) -> Result<i32> {
        self.read_adc_fixed(channel).map(AdcSample::voltage_mv)
    }

    /// Number of addressable channels (`0..channel_count()`).
    fn channel_count(&self) -> u8;
}

impl<A: AdcChannel + ?Sized> AdcChannel for &mut A {
    fn read_adc_fixed(&mut self, channel: u8) -> Result<AdcSample> {
        (**self).read_adc_fixed(channel)
    }

    fn read_mv(&mut self, channel: u8) -> Result<i32> {
        (**self).read_mv(channel)
    }

    fn channel_count(&self) -> u8 {
        (**self).channel_count()
    }
}

/// Async twin of [`AdcChannel`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncAdcChannel {
    /// Async counterpart to [`AdcChannel::read_adc_fixed`].
    async fn read_adc_fixed_async(&mut self, channel: u8) -> Result<AdcSample>;

    /// Async counterpart to [`AdcChannel::read_mv`].
    async fn read_mv_async(&mut self, channel: u8) -> Result<i32> {
        self.read_adc_fixed_async(channel)
            .await
            .map(AdcSample::voltage_mv)
    }

    /// Number of addressable channels (`0..channel_count()`).
    fn channel_count(&self) -> u8;
}

#[cfg(feature = "async")]
impl<A: AsyncAdcChannel + ?Sized> AsyncAdcChannel for &mut A {
    async fn read_adc_fixed_async(&mut self, channel: u8) -> Result<AdcSample> {
        (**self).read_adc_fixed_async(channel).await
    }

    async fn read_mv_async(&mut self, channel: u8) -> Result<i32> {
        (**self).read_mv_async(channel).await
    }

    fn channel_count(&self) -> u8 {
        (**self).channel_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyAdc([AdcSample; 2]);

    impl AdcChannel for DummyAdc {
        fn read_adc_fixed(&mut self, channel: u8) -> Result<AdcSample> {
            self.0
                .get(channel as usize)
                .copied()
                .ok_or(Status::INVALID_ARGUMENT)
        }

        fn channel_count(&self) -> u8 {
            2
        }
    }

    #[test]
    fn helpers_and_blanket_mut_ref_work_without_floats() {
        let mut dev = DummyAdc([
            AdcSample {
                raw: 16_000,
                voltage_uv: 2_000_500,
            },
            AdcSample {
                raw: -8_000,
                voltage_uv: -1_000_600,
            },
        ]);
        let adc: &mut dyn AdcChannel = &mut dev;
        assert_eq!(adc.channel_count(), 2);
        assert_eq!(adc.read_mv(0), Ok(2_001));
        assert_eq!(adc.read_mv(1), Ok(-1_001));
        assert_eq!(adc.read_adc_fixed(2), Err(Status::INVALID_ARGUMENT));
    }
}
