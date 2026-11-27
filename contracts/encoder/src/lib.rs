//! Generic zero-float, zero-allocation `#![no_std]` rotary encoder contract.
//!
//! [`RotaryEncoder`] (and its opt-in `feature = "async"` [`AsyncRotaryEncoder`] twin) lets
//! bare-metal firmware read discrete rotary angle counts and rounded integer centi-degrees
//! (`0..=35_999`, hundredths of a degree) without floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Converts a discrete rotary count `raw` in `0..=max_raw` (out of `steps = max_raw + 1` steps per
/// 360° revolution) into rounded centi-degrees in `0..=35_999` (`0.00°..=359.99°`).
///
/// Values above `max_raw` are clamped to `max_raw`, and the output is capped at `35_999`.
/// Uses pure 32-bit integer arithmetic with no overflow for any `u16` input:
/// `65_535 * 36_000 + 32_768 = 2_359_292_768 <= u32::MAX`.
pub const fn raw_to_cdeg(raw: u16, max_raw: u16) -> u16 {
    let clamped = if raw > max_raw { max_raw } else { raw };
    let steps = (max_raw as u32) + 1;
    let cdeg = ((clamped as u32) * 36_000 + (steps / 2)) / steps;
    if cdeg > 35_999 { 35_999 } else { cdeg as u16 }
}

/// Generic zero-float, zero-allocation synchronous rotary encoder trait.
pub trait RotaryEncoder {
    /// Reads the raw discrete encoder angle in `0..=self.max_raw()`.
    fn raw_angle(&mut self) -> Result<u16>;

    /// Maximum valid raw count (for example `4095` for a 12-bit encoder).
    fn max_raw(&self) -> u16;

    /// Reads the current angle in hundredths of a degree (`0..=35_999`).
    fn angle_cdeg(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.raw_angle()?, self.max_raw()))
    }
}

impl<E: RotaryEncoder + ?Sized> RotaryEncoder for &mut E {
    fn raw_angle(&mut self) -> Result<u16> {
        (**self).raw_angle()
    }

    fn max_raw(&self) -> u16 {
        (**self).max_raw()
    }

    fn angle_cdeg(&mut self) -> Result<u16> {
        (**self).angle_cdeg()
    }
}

/// Async twin of [`RotaryEncoder`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncRotaryEncoder {
    /// Async counterpart to [`RotaryEncoder::raw_angle`].
    async fn raw_angle_async(&mut self) -> Result<u16>;

    /// Maximum valid raw count (for example `4095` for a 12-bit encoder).
    fn max_raw(&self) -> u16;

    /// Async counterpart to [`RotaryEncoder::angle_cdeg`].
    async fn angle_cdeg_async(&mut self) -> Result<u16> {
        Ok(raw_to_cdeg(self.raw_angle_async().await?, self.max_raw()))
    }
}

#[cfg(feature = "async")]
impl<E: AsyncRotaryEncoder + ?Sized> AsyncRotaryEncoder for &mut E {
    async fn raw_angle_async(&mut self) -> Result<u16> {
        (**self).raw_angle_async().await
    }

    fn max_raw(&self) -> u16 {
        (**self).max_raw()
    }

    async fn angle_cdeg_async(&mut self) -> Result<u16> {
        (**self).angle_cdeg_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyEncoder {
        max_raw: u16,
        raw: u16,
        fail: Option<Status>,
    }

    impl DummyEncoder {
        const fn new(max_raw: u16, raw: u16) -> Self {
            Self {
                max_raw,
                raw,
                fail: None,
            }
        }
    }

    impl RotaryEncoder for DummyEncoder {
        fn raw_angle(&mut self) -> Result<u16> {
            if let Some(status) = self.fail {
                return Err(status);
            }
            Ok(self.raw)
        }

        fn max_raw(&self) -> u16 {
            self.max_raw
        }
    }

    #[cfg(feature = "async")]
    impl AsyncRotaryEncoder for DummyEncoder {
        async fn raw_angle_async(&mut self) -> Result<u16> {
            self.raw_angle()
        }

        fn max_raw(&self) -> u16 {
            self.max_raw
        }
    }

    #[test]
    fn raw_to_cdeg_handles_bounds_resolutions_and_rounding() {
        // 12-bit encoder (4096 steps, max_raw = 4095).
        assert_eq!(raw_to_cdeg(0, 4095), 0);
        assert_eq!(raw_to_cdeg(1, 4095), 9); // 0.08789° -> 0.09°
        assert_eq!(raw_to_cdeg(1024, 4095), 9_000);
        assert_eq!(raw_to_cdeg(2048, 4095), 18_000);
        assert_eq!(raw_to_cdeg(3072, 4095), 27_000);
        assert_eq!(raw_to_cdeg(4095, 4095), 35_991);
        // Out-of-range raw clamps to max_raw.
        assert_eq!(raw_to_cdeg(5000, 4095), 35_991);
        assert_eq!(raw_to_cdeg(u16::MAX, 4095), 35_991);

        // 14-bit encoder (16384 steps, max_raw = 16383).
        assert_eq!(raw_to_cdeg(0, 16_383), 0);
        assert_eq!(raw_to_cdeg(4_096, 16_383), 9_000);
        assert_eq!(raw_to_cdeg(8_192, 16_383), 18_000);
        assert_eq!(raw_to_cdeg(12_288, 16_383), 27_000);
        assert_eq!(raw_to_cdeg(16_383, 16_383), 35_998);
        assert_eq!(raw_to_cdeg(u16::MAX, 16_383), 35_998);

        // 16-bit encoder (65536 steps, max_raw = 65535).
        assert_eq!(raw_to_cdeg(0, u16::MAX), 0);
        assert_eq!(raw_to_cdeg(16_384, u16::MAX), 9_000);
        assert_eq!(raw_to_cdeg(32_768, u16::MAX), 18_000);
        assert_eq!(raw_to_cdeg(49_152, u16::MAX), 27_000);
        assert_eq!(raw_to_cdeg(u16::MAX, u16::MAX), 35_999);

        // Degenerate 1-step encoder (max_raw = 0).
        assert_eq!(raw_to_cdeg(0, 0), 0);
        assert_eq!(raw_to_cdeg(1, 0), 0);
        assert_eq!(raw_to_cdeg(u16::MAX, 0), 0);
    }

    #[test]
    fn dyn_rotary_encoder_and_blanket_mut_ref_work() {
        let mut dev = DummyEncoder::new(4095, 1024);
        {
            let mut enc: &mut dyn RotaryEncoder = &mut dev;
            assert_eq!(enc.max_raw(), 4095);
            assert_eq!(enc.raw_angle(), Ok(1024));
            assert_eq!(enc.angle_cdeg(), Ok(9_000));

            // Exercise blanket `impl<E: RotaryEncoder + ?Sized> RotaryEncoder for &mut E`.
            let nested = &mut enc;
            assert_eq!(nested.max_raw(), 4095);
            assert_eq!(nested.raw_angle(), Ok(1024));
            assert_eq!(nested.angle_cdeg(), Ok(9_000));
        }

        dev.raw = 4095;
        {
            let enc: &mut dyn RotaryEncoder = &mut dev;
            assert_eq!(enc.angle_cdeg(), Ok(35_991));
        }

        dev.fail = Some(Status::BUSY);
        {
            let enc: &mut dyn RotaryEncoder = &mut dev;
            assert_eq!(enc.raw_angle(), Err(Status::BUSY));
            assert_eq!(enc.angle_cdeg(), Err(Status::BUSY));
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_rotary_encoder_and_blanket_mut_ref_work() {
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

        async fn read_generic<E: AsyncRotaryEncoder>(
            mut enc: E,
        ) -> (u16, Result<u16>, Result<u16>) {
            let max = enc.max_raw();
            let raw = enc.raw_angle_async().await;
            let cdeg = enc.angle_cdeg_async().await;
            (max, raw, cdeg)
        }

        let mut dev = DummyEncoder::new(4095, 2048);
        assert_eq!(
            block_on(read_generic(&mut dev)),
            (4095, Ok(2048), Ok(18_000))
        );

        dev.fail = Some(Status::IO);
        assert_eq!(
            block_on(read_generic(&mut dev)),
            (4095, Err(Status::IO), Err(Status::IO))
        );
    }
}
