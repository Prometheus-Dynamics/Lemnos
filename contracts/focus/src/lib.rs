//! Generic zero-float, zero-allocation `#![no_std]` focus actuator contract.
//!
//! [`FocusActuator`] (and its opt-in `feature = "async"` [`AsyncFocusActuator`] twin) lets
//! bare-metal firmware command discrete focus positions and normalized `u16` ratios across
//! voice-coil motor (VCM) lens actuators without floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Converts a normalized full-scale `u16` ratio (`0..=65535`) into a discrete actuator position
/// (`0..=max_position`) using rounded pure 32-bit integer arithmetic.
///
/// The intermediate product fits within `u32` for every `u16` input:
/// `65_535 * 65_535 + 32_767 = 4_294_868_992 <= u32::MAX`.
pub const fn ratio_u16_to_position(ratio: u16, max_position: u16) -> u16 {
    (((ratio as u32) * (max_position as u32) + 32_767) / 65_535) as u16
}

/// Generic zero-float, zero-allocation synchronous focus actuator trait.
pub trait FocusActuator {
    /// Moves the actuator to discrete `position` in `0..=self.max_position()`.
    ///
    /// Implementations must return `Status::INVALID_ARGUMENT` if `position > self.max_position()`.
    fn set_position(&mut self, position: u16) -> Result<()>;

    /// Last commanded discrete position.
    fn position(&self) -> u16;

    /// Maximum valid discrete position (for example `1023` for a 10-bit VCM DAC).
    fn max_position(&self) -> u16;

    /// Moves the actuator from a normalized full-scale ratio (`0` = `0`, `65535` = `max_position()`).
    fn set_ratio_u16(&mut self, ratio: u16) -> Result<()> {
        let pos = ratio_u16_to_position(ratio, self.max_position());
        self.set_position(pos)
    }
}

impl<F: FocusActuator + ?Sized> FocusActuator for &mut F {
    fn set_position(&mut self, position: u16) -> Result<()> {
        (**self).set_position(position)
    }

    fn position(&self) -> u16 {
        (**self).position()
    }

    fn max_position(&self) -> u16 {
        (**self).max_position()
    }

    fn set_ratio_u16(&mut self, ratio: u16) -> Result<()> {
        (**self).set_ratio_u16(ratio)
    }
}

/// Async twin of [`FocusActuator`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncFocusActuator {
    /// Async counterpart to [`FocusActuator::set_position`].
    async fn set_position_async(&mut self, position: u16) -> Result<()>;

    /// Last commanded discrete position.
    fn position(&self) -> u16;

    /// Maximum valid discrete position (for example `1023` for a 10-bit VCM DAC).
    fn max_position(&self) -> u16;

    /// Async counterpart to [`FocusActuator::set_ratio_u16`].
    async fn set_ratio_u16_async(&mut self, ratio: u16) -> Result<()> {
        let pos = ratio_u16_to_position(ratio, self.max_position());
        self.set_position_async(pos).await
    }
}

#[cfg(feature = "async")]
impl<F: AsyncFocusActuator + ?Sized> AsyncFocusActuator for &mut F {
    async fn set_position_async(&mut self, position: u16) -> Result<()> {
        (**self).set_position_async(position).await
    }

    fn position(&self) -> u16 {
        (**self).position()
    }

    fn max_position(&self) -> u16 {
        (**self).max_position()
    }

    async fn set_ratio_u16_async(&mut self, ratio: u16) -> Result<()> {
        (**self).set_ratio_u16_async(ratio).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyFocus {
        max_position: u16,
        position: u16,
    }

    impl DummyFocus {
        const fn new(max_position: u16) -> Self {
            Self {
                max_position,
                position: 0,
            }
        }
    }

    impl FocusActuator for DummyFocus {
        fn set_position(&mut self, position: u16) -> Result<()> {
            if position > self.max_position {
                return Err(Status::INVALID_ARGUMENT);
            }
            self.position = position;
            Ok(())
        }

        fn position(&self) -> u16 {
            self.position
        }

        fn max_position(&self) -> u16 {
            self.max_position
        }
    }

    #[cfg(feature = "async")]
    impl AsyncFocusActuator for DummyFocus {
        async fn set_position_async(&mut self, position: u16) -> Result<()> {
            self.set_position(position)
        }

        fn position(&self) -> u16 {
            self.position
        }

        fn max_position(&self) -> u16 {
            self.max_position
        }
    }

    #[test]
    fn ratio_u16_to_position_handles_bounds_and_rounding() {
        assert_eq!(ratio_u16_to_position(0, 1023), 0);
        assert_eq!(ratio_u16_to_position(u16::MAX, 1023), 1023);
        assert_eq!(ratio_u16_to_position(32_767, 1023), 511);
        assert_eq!(ratio_u16_to_position(32_768, 1023), 512);
        assert_eq!(ratio_u16_to_position(0, 0), 0);
        assert_eq!(ratio_u16_to_position(u16::MAX, 0), 0);
        assert_eq!(ratio_u16_to_position(u16::MAX, u16::MAX), u16::MAX);
        assert_eq!(ratio_u16_to_position(1, u16::MAX), 1);
    }

    #[test]
    fn dyn_focus_actuator_and_blanket_mut_ref_work() {
        let mut dev = DummyFocus::new(1023);
        {
            let mut actuator: &mut dyn FocusActuator = &mut dev;
            assert_eq!(actuator.max_position(), 1023);
            assert_eq!(actuator.position(), 0);
            assert_eq!(actuator.set_position(400), Ok(()));
            assert_eq!(actuator.position(), 400);
            assert_eq!(actuator.set_ratio_u16(32_768), Ok(()));
            assert_eq!(actuator.position(), 512);
            assert_eq!(actuator.set_position(1024), Err(Status::INVALID_ARGUMENT));
            assert_eq!(actuator.position(), 512);

            // Exercise blanket `impl<F: FocusActuator + ?Sized> FocusActuator for &mut F`.
            let nested = &mut actuator;
            assert_eq!(nested.set_ratio_u16(u16::MAX), Ok(()));
            assert_eq!(nested.position(), 1023);
        }
        assert_eq!(dev.position, 1023);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_focus_actuator_and_blanket_mut_ref_work() {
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

        async fn drive<F: AsyncFocusActuator>(mut actuator: F) {
            assert_eq!(actuator.max_position(), 1023);
            assert_eq!(actuator.position(), 0);
            assert_eq!(actuator.set_position_async(256).await, Ok(()));
            assert_eq!(actuator.position(), 256);
            assert_eq!(actuator.set_ratio_u16_async(32_768).await, Ok(()));
            assert_eq!(actuator.position(), 512);
            assert_eq!(
                actuator.set_position_async(1024).await,
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(actuator.position(), 512);
        }

        let mut dev = DummyFocus::new(1023);
        block_on(drive(&mut dev));
        assert_eq!(dev.position, 512);
    }
}
