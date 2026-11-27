//! Generic zero-float, zero-allocation `#![no_std]` digital-to-analog converter (DAC) contract.
//!
//! [`DacChannel`] (and its opt-in `feature = "async"` [`AsyncDacChannel`] twin) lets bare-metal
//! firmware set raw DAC codes and normalized `u16` full-scale ratios polymorphically across
//! external I2C/SPI DACs without floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Converts a normalized full-scale `u16` ratio (`0..=65535`) into a raw DAC code (`0..=max_raw`)
/// using rounded pure 32-bit integer arithmetic.
///
/// The intermediate product fits within `u32` for every `u16` input:
/// `65_535 * 65_535 + 32_767 = 4_294_868_992 <= u32::MAX`.
pub const fn ratio_u16_to_raw(ratio: u16, max_raw: u16) -> u16 {
    (((ratio as u32) * (max_raw as u32) + 32_767) / 65_535) as u16
}

/// Generic zero-float, zero-allocation synchronous multi-channel DAC trait.
pub trait DacChannel {
    /// Sets zero-based output `channel` to a raw DAC code in `0..=self.max_raw()`.
    ///
    /// Implementations must return `Status::INVALID_ARGUMENT` if `channel >= channel_count()`
    /// or `raw > max_raw()`.
    fn set_raw(&mut self, channel: u8, raw: u16) -> Result<()>;

    /// Maximum valid raw DAC code (for example `4095` for a 12-bit DAC).
    fn max_raw(&self) -> u16;

    /// Number of addressable output channels (`0..channel_count()`).
    fn channel_count(&self) -> u8;

    /// Sets output `channel` from a normalized full-scale ratio (`0` = zero, `65535` = `max_raw()`).
    fn set_ratio_u16(&mut self, channel: u8, ratio: u16) -> Result<()> {
        let raw = ratio_u16_to_raw(ratio, self.max_raw());
        self.set_raw(channel, raw)
    }
}

impl<D: DacChannel + ?Sized> DacChannel for &mut D {
    fn set_raw(&mut self, channel: u8, raw: u16) -> Result<()> {
        (**self).set_raw(channel, raw)
    }

    fn max_raw(&self) -> u16 {
        (**self).max_raw()
    }

    fn channel_count(&self) -> u8 {
        (**self).channel_count()
    }

    fn set_ratio_u16(&mut self, channel: u8, ratio: u16) -> Result<()> {
        (**self).set_ratio_u16(channel, ratio)
    }
}

/// Async twin of [`DacChannel`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncDacChannel {
    /// Async counterpart to [`DacChannel::set_raw`].
    async fn set_raw_async(&mut self, channel: u8, raw: u16) -> Result<()>;

    /// Maximum valid raw DAC code (for example `4095` for a 12-bit DAC).
    fn max_raw(&self) -> u16;

    /// Number of addressable output channels (`0..channel_count()`).
    fn channel_count(&self) -> u8;

    /// Async counterpart to [`DacChannel::set_ratio_u16`].
    async fn set_ratio_u16_async(&mut self, channel: u8, ratio: u16) -> Result<()> {
        let raw = ratio_u16_to_raw(ratio, self.max_raw());
        self.set_raw_async(channel, raw).await
    }
}

#[cfg(feature = "async")]
impl<D: AsyncDacChannel + ?Sized> AsyncDacChannel for &mut D {
    async fn set_raw_async(&mut self, channel: u8, raw: u16) -> Result<()> {
        (**self).set_raw_async(channel, raw).await
    }

    fn max_raw(&self) -> u16 {
        (**self).max_raw()
    }

    fn channel_count(&self) -> u8 {
        (**self).channel_count()
    }

    async fn set_ratio_u16_async(&mut self, channel: u8, ratio: u16) -> Result<()> {
        (**self).set_ratio_u16_async(channel, ratio).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyDac {
        max_raw: u16,
        outputs: [u16; 2],
    }

    impl DummyDac {
        const fn new(max_raw: u16) -> Self {
            Self {
                max_raw,
                outputs: [0; 2],
            }
        }
    }

    impl DacChannel for DummyDac {
        fn set_raw(&mut self, channel: u8, raw: u16) -> Result<()> {
            if raw > self.max_raw {
                return Err(Status::INVALID_ARGUMENT);
            }
            let Some(slot) = self.outputs.get_mut(channel as usize) else {
                return Err(Status::INVALID_ARGUMENT);
            };
            *slot = raw;
            Ok(())
        }

        fn max_raw(&self) -> u16 {
            self.max_raw
        }

        fn channel_count(&self) -> u8 {
            2
        }
    }

    #[cfg(feature = "async")]
    impl AsyncDacChannel for DummyDac {
        async fn set_raw_async(&mut self, channel: u8, raw: u16) -> Result<()> {
            self.set_raw(channel, raw)
        }

        fn max_raw(&self) -> u16 {
            self.max_raw
        }

        fn channel_count(&self) -> u8 {
            2
        }
    }

    #[test]
    fn ratio_u16_to_raw_handles_bounds_and_rounding() {
        assert_eq!(ratio_u16_to_raw(0, 4095), 0);
        assert_eq!(ratio_u16_to_raw(u16::MAX, 4095), 4095);
        assert_eq!(ratio_u16_to_raw(32_767, 4095), 2047);
        assert_eq!(ratio_u16_to_raw(32_768, 4095), 2048);
        assert_eq!(ratio_u16_to_raw(0, 0), 0);
        assert_eq!(ratio_u16_to_raw(u16::MAX, 0), 0);
        assert_eq!(ratio_u16_to_raw(u16::MAX, u16::MAX), u16::MAX);
        assert_eq!(ratio_u16_to_raw(1, u16::MAX), 1);
    }

    #[test]
    fn dyn_dac_channel_and_blanket_mut_ref_work() {
        let mut dev = DummyDac::new(4095);
        {
            let mut dac: &mut dyn DacChannel = &mut dev;
            assert_eq!(dac.channel_count(), 2);
            assert_eq!(dac.max_raw(), 4095);
            assert_eq!(dac.set_raw(0, 1234), Ok(()));
            assert_eq!(dac.set_ratio_u16(1, 32_768), Ok(()));
            assert_eq!(dac.set_raw(2, 0), Err(Status::INVALID_ARGUMENT));
            assert_eq!(dac.set_raw(0, 4096), Err(Status::INVALID_ARGUMENT));

            // Exercise blanket `impl<D: DacChannel + ?Sized> DacChannel for &mut D`.
            let nested = &mut dac;
            assert_eq!(nested.set_ratio_u16(0, u16::MAX), Ok(()));
        }
        assert_eq!(dev.outputs, [4095, 2048]);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_dac_channel_and_blanket_mut_ref_work() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut fut = pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("sync test future returned Pending"),
            }
        }

        async fn drive<D: AsyncDacChannel>(mut dac: D) {
            assert_eq!(dac.channel_count(), 2);
            assert_eq!(dac.max_raw(), 4095);
            assert_eq!(dac.set_raw_async(0, 1000).await, Ok(()));
            assert_eq!(dac.set_ratio_u16_async(1, 32_768).await, Ok(()));
            assert_eq!(dac.set_raw_async(2, 0).await, Err(Status::INVALID_ARGUMENT));
            assert_eq!(
                dac.set_raw_async(0, 4096).await,
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let mut dev = DummyDac::new(4095);
        block_on(drive(&mut dev));
        assert_eq!(dev.outputs, [1000, 2048]);
    }
}
