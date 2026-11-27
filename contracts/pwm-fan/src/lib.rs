//! Generic zero-float, zero-allocation `#![no_std]` PWM fan controller contract.
//!
//! [`FanControl`] (and its opt-in `feature = "async"` [`AsyncFanControl`] twin) lets bare-metal
//! firmware command fan duty cycle in permille (`0..=1_000`) and read tachometer speed in RPM
//! without floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Maximum valid fan duty cycle in permille (`1_000` = 100.0%).
pub const MAX_DUTY_PERMILLE: u16 = 1_000;

/// Generic zero-float, zero-allocation synchronous PWM fan controller trait.
pub trait FanControl {
    /// Sets the target fan duty cycle in permille (`0..=1_000`, where `1_000` = 100.0%).
    ///
    /// Implementations must return `Err(Status::INVALID_ARGUMENT)` if `permille > 1_000`.
    fn set_duty_permille(&mut self, permille: u16) -> Result<()>;

    /// Reads the current commanded or active fan duty cycle in permille (`0..=1_000`).
    fn duty_permille(&mut self) -> Result<u16>;

    /// Reads the tachometer speed in RPM.
    ///
    /// Returns `Ok(None)` when tachometer sensing is unavailable or disabled, and `Ok(Some(0))`
    /// when tachometer sensing is enabled and the fan is stalled or stopped.
    fn read_rpm(&mut self) -> Result<Option<u32>>;
}

impl<F: FanControl + ?Sized> FanControl for &mut F {
    fn set_duty_permille(&mut self, permille: u16) -> Result<()> {
        (**self).set_duty_permille(permille)
    }

    fn duty_permille(&mut self) -> Result<u16> {
        (**self).duty_permille()
    }

    fn read_rpm(&mut self) -> Result<Option<u32>> {
        (**self).read_rpm()
    }
}

/// Async twin of [`FanControl`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncFanControl {
    /// Async counterpart to [`FanControl::set_duty_permille`].
    async fn set_duty_permille_async(&mut self, permille: u16) -> Result<()>;

    /// Async counterpart to [`FanControl::duty_permille`].
    async fn duty_permille_async(&mut self) -> Result<u16>;

    /// Async counterpart to [`FanControl::read_rpm`].
    async fn read_rpm_async(&mut self) -> Result<Option<u32>>;
}

#[cfg(feature = "async")]
impl<F: AsyncFanControl + ?Sized> AsyncFanControl for &mut F {
    async fn set_duty_permille_async(&mut self, permille: u16) -> Result<()> {
        (**self).set_duty_permille_async(permille).await
    }

    async fn duty_permille_async(&mut self) -> Result<u16> {
        (**self).duty_permille_async().await
    }

    async fn read_rpm_async(&mut self) -> Result<Option<u32>> {
        (**self).read_rpm_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyFan {
        duty: u16,
        rpm: Option<u32>,
        fail: Option<Status>,
    }

    impl DummyFan {
        const fn new(rpm: Option<u32>) -> Self {
            Self {
                duty: 0,
                rpm,
                fail: None,
            }
        }
    }

    impl FanControl for DummyFan {
        fn set_duty_permille(&mut self, permille: u16) -> Result<()> {
            if let Some(status) = self.fail {
                return Err(status);
            }
            if permille > MAX_DUTY_PERMILLE {
                return Err(Status::INVALID_ARGUMENT);
            }
            self.duty = permille;
            Ok(())
        }

        fn duty_permille(&mut self) -> Result<u16> {
            if let Some(status) = self.fail {
                return Err(status);
            }
            Ok(self.duty)
        }

        fn read_rpm(&mut self) -> Result<Option<u32>> {
            if let Some(status) = self.fail {
                return Err(status);
            }
            Ok(self.rpm)
        }
    }

    #[cfg(feature = "async")]
    impl AsyncFanControl for DummyFan {
        async fn set_duty_permille_async(&mut self, permille: u16) -> Result<()> {
            self.set_duty_permille(permille)
        }

        async fn duty_permille_async(&mut self) -> Result<u16> {
            self.duty_permille()
        }

        async fn read_rpm_async(&mut self) -> Result<Option<u32>> {
            self.read_rpm()
        }
    }

    #[test]
    fn dyn_fan_control_bounds_rpm_and_blanket_mut_ref_work() {
        let mut dev = DummyFan::new(Some(2_400));
        {
            let mut fan: &mut dyn FanControl = &mut dev;
            assert_eq!(fan.duty_permille(), Ok(0));
            assert_eq!(fan.read_rpm(), Ok(Some(2_400)));
            assert_eq!(fan.set_duty_permille(500), Ok(()));
            assert_eq!(fan.duty_permille(), Ok(500));
            assert_eq!(
                fan.set_duty_permille(MAX_DUTY_PERMILLE + 1),
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(fan.duty_permille(), Ok(500));

            // Exercise blanket `impl<F: FanControl + ?Sized> FanControl for &mut F`.
            let nested = &mut fan;
            assert_eq!(nested.set_duty_permille(MAX_DUTY_PERMILLE), Ok(()));
            assert_eq!(nested.duty_permille(), Ok(MAX_DUTY_PERMILLE));
            assert_eq!(nested.read_rpm(), Ok(Some(2_400)));
        }
        assert_eq!(dev.duty, MAX_DUTY_PERMILLE);

        // Stalled fan (`Some(0)`) vs unavailable tachometer (`None`).
        dev.rpm = Some(0);
        {
            let fan: &mut dyn FanControl = &mut dev;
            assert_eq!(fan.read_rpm(), Ok(Some(0)));
        }

        dev.rpm = None;
        {
            let fan: &mut dyn FanControl = &mut dev;
            assert_eq!(fan.read_rpm(), Ok(None));
        }

        dev.fail = Some(Status::IO);
        {
            let fan: &mut dyn FanControl = &mut dev;
            assert_eq!(fan.set_duty_permille(250), Err(Status::IO));
            assert_eq!(fan.duty_permille(), Err(Status::IO));
            assert_eq!(fan.read_rpm(), Err(Status::IO));
        }
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_fan_control_and_blanket_mut_ref_work() {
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

        async fn drive<F: AsyncFanControl>(mut fan: F) {
            assert_eq!(fan.duty_permille_async().await, Ok(0));
            assert_eq!(fan.set_duty_permille_async(750).await, Ok(()));
            assert_eq!(fan.duty_permille_async().await, Ok(750));
            assert_eq!(
                fan.set_duty_permille_async(MAX_DUTY_PERMILLE + 1).await,
                Err(Status::INVALID_ARGUMENT)
            );
            assert_eq!(fan.duty_permille_async().await, Ok(750));
            assert_eq!(fan.read_rpm_async().await, Ok(Some(1_800)));
        }

        let mut dev = DummyFan::new(Some(1_800));
        block_on(drive(&mut dev));
        assert_eq!(dev.duty, 750);

        dev.rpm = None;
        assert_eq!(block_on(dev.read_rpm_async()), Ok(None));

        dev.fail = Some(Status::BUSY);
        assert_eq!(
            block_on(dev.set_duty_permille_async(100)),
            Err(Status::BUSY)
        );
        assert_eq!(block_on(dev.duty_permille_async()), Err(Status::BUSY));
        assert_eq!(block_on(dev.read_rpm_async()), Err(Status::BUSY));
    }
}
