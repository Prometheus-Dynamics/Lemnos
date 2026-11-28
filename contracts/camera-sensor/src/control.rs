//! Generic zero-allocation `#![no_std]` sensor control traits for bare-metal streaming and
//! auto-exposure loops.
//!
//! Unlike the wire-level [`crate::CameraSensor`] contract (which speaks sensor-native register
//! units to the daemon), [`CameraControl`], [`BudgetCappedExposure`], and their opt-in async
//! twins ([`AsyncCameraControl`], [`AsyncBudgetCappedExposure`]) accept sensor-agnostic physical
//! units (microseconds, Q8.8 gain multiplier, tenths of a hertz) so bare-metal AE/AWB and
//! capture loops can operate generically across sensors without knowing per-chip register maps.

use lemnos_core::Result;

/// Generic zero-allocation synchronous control trait for bare-metal image sensors.
pub trait CameraControl {
    /// Starts MIPI-CSI frame streaming.
    fn stream_on(&mut self) -> Result<()>;

    /// Stops MIPI-CSI frame streaming and puts the link into standby / LP-11 idle.
    fn stream_off(&mut self) -> Result<()>;

    /// Sets exposure time in microseconds, clamped to the active mode's valid range.
    ///
    /// Returns the sensor-native exposure count written (for example whole lines or fractional
    /// line steps).
    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32>;

    /// Sets analogue gain from a Q8.8 fixed-point multiplier (`256` = `1.0x`, `512` = `2.0x`),
    /// returning the sensor-native gain register code written.
    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16>;

    /// Adjusts frame length (`VTS`) to target `fps_x10` (`Hz * 10`, e.g. `300` = `30.0 fps`),
    /// returning the achieved frame rate in tenths of a hertz.
    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32>;

    /// Enables or disables horizontal mirror.
    fn set_hflip(&mut self, flip: bool) -> Result<()>;

    /// Enables or disables vertical flip.
    fn set_vflip(&mut self, flip: bool) -> Result<()>;
}

impl<C: CameraControl + ?Sized> CameraControl for &mut C {
    fn stream_on(&mut self) -> Result<()> {
        (**self).stream_on()
    }

    fn stream_off(&mut self) -> Result<()> {
        (**self).stream_off()
    }

    fn set_exposure_us(&mut self, exposure_us: u32) -> Result<u32> {
        (**self).set_exposure_us(exposure_us)
    }

    fn set_gain_q8(&mut self, gain_q8: u16) -> Result<u16> {
        (**self).set_gain_q8(gain_q8)
    }

    fn set_frame_rate_hz_x10(&mut self, fps_x10: u32) -> Result<u32> {
        (**self).set_frame_rate_hz_x10(fps_x10)
    }

    fn set_hflip(&mut self, flip: bool) -> Result<()> {
        (**self).set_hflip(flip)
    }

    fn set_vflip(&mut self, flip: bool) -> Result<()> {
        (**self).set_vflip(flip)
    }
}

/// Async twin of [`CameraControl`] for interrupt- or DMA-driven I2C hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncCameraControl {
    /// Async counterpart to [`CameraControl::stream_on`].
    async fn stream_on_async(&mut self) -> Result<()>;

    /// Async counterpart to [`CameraControl::stream_off`].
    async fn stream_off_async(&mut self) -> Result<()>;

    /// Async counterpart to [`CameraControl::set_exposure_us`].
    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32>;

    /// Async counterpart to [`CameraControl::set_gain_q8`].
    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16>;

    /// Async counterpart to [`CameraControl::set_frame_rate_hz_x10`].
    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32>;

    /// Async counterpart to [`CameraControl::set_hflip`].
    async fn set_hflip_async(&mut self, flip: bool) -> Result<()>;

    /// Async counterpart to [`CameraControl::set_vflip`].
    async fn set_vflip_async(&mut self, flip: bool) -> Result<()>;
}

#[cfg(feature = "async")]
impl<C: AsyncCameraControl + ?Sized> AsyncCameraControl for &mut C {
    async fn stream_on_async(&mut self) -> Result<()> {
        (**self).stream_on_async().await
    }

    async fn stream_off_async(&mut self) -> Result<()> {
        (**self).stream_off_async().await
    }

    async fn set_exposure_us_async(&mut self, exposure_us: u32) -> Result<u32> {
        (**self).set_exposure_us_async(exposure_us).await
    }

    async fn set_gain_q8_async(&mut self, gain_q8: u16) -> Result<u16> {
        (**self).set_gain_q8_async(gain_q8).await
    }

    async fn set_frame_rate_hz_x10_async(&mut self, fps_x10: u32) -> Result<u32> {
        (**self).set_frame_rate_hz_x10_async(fps_x10).await
    }

    async fn set_hflip_async(&mut self, flip: bool) -> Result<()> {
        (**self).set_hflip_async(flip).await
    }

    async fn set_vflip_async(&mut self, flip: bool) -> Result<()> {
        (**self).set_vflip_async(flip).await
    }
}

/// Generic zero-allocation synchronous frame-budget exposure clamping trait for bare-metal image
/// sensors.
///
/// Auto-exposure controllers use this trait to query the active frame period and maximum safe
/// exposure for a chosen vertical-blanking guard, and to program exposure clamped inside that
/// budget without knowing per-chip register maps or lengthening `VTS`.
pub trait BudgetCappedExposure {
    /// Returns the active mode's frame period in microseconds at the current `VTS`, or `None` when
    /// no mode has been configured yet.
    fn frame_period_us(&self) -> Option<u32>;

    /// Returns the maximum exposure in microseconds that fits inside the active frame period minus
    /// `vblank_guard_us` and the sensor's hardware exposure margin, or `None` when no mode has
    /// been configured yet.
    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32>;

    /// Programs exposure in microseconds strictly capped inside the active frame period minus
    /// `vblank_guard_us` and the sensor's hardware exposure margin, without mutating `VTS`.
    ///
    /// Returns the sensor-native exposure count written (whole lines or fractional line steps).
    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32>;
}

impl<C: BudgetCappedExposure + ?Sized> BudgetCappedExposure for &mut C {
    fn frame_period_us(&self) -> Option<u32> {
        (**self).frame_period_us()
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        (**self).max_exposure_us(vblank_guard_us)
    }

    fn set_budget_capped_exposure_us(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        (**self).set_budget_capped_exposure_us(desired_us, vblank_guard_us)
    }
}

/// Async twin of [`BudgetCappedExposure`] for interrupt- or DMA-driven I2C hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncBudgetCappedExposure {
    /// Returns the active mode's frame period in microseconds at the current `VTS`, or `None` when
    /// no mode has been configured yet.
    fn frame_period_us(&self) -> Option<u32>;

    /// Returns the maximum exposure in microseconds that fits inside the active frame period minus
    /// `vblank_guard_us` and the sensor's hardware exposure margin, or `None` when no mode has
    /// been configured yet.
    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32>;

    /// Async counterpart to [`BudgetCappedExposure::set_budget_capped_exposure_us`].
    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32>;
}

#[cfg(feature = "async")]
impl<C: AsyncBudgetCappedExposure + ?Sized> AsyncBudgetCappedExposure for &mut C {
    fn frame_period_us(&self) -> Option<u32> {
        (**self).frame_period_us()
    }

    fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
        (**self).max_exposure_us(vblank_guard_us)
    }

    async fn set_budget_capped_exposure_us_async(
        &mut self,
        desired_us: u32,
        vblank_guard_us: u32,
    ) -> Result<u32> {
        (**self)
            .set_budget_capped_exposure_us_async(desired_us, vblank_guard_us)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::Status;

    struct SyncDummySensor {
        period_us: Option<u32>,
        margin_us: u32,
        last_written_us: u32,
    }

    impl BudgetCappedExposure for SyncDummySensor {
        fn frame_period_us(&self) -> Option<u32> {
            self.period_us
        }

        fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
            let period = self.period_us?;
            Some(
                period
                    .saturating_sub(vblank_guard_us)
                    .saturating_sub(self.margin_us),
            )
        }

        fn set_budget_capped_exposure_us(
            &mut self,
            desired_us: u32,
            vblank_guard_us: u32,
        ) -> Result<u32> {
            let cap = self
                .max_exposure_us(vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let applied = desired_us.min(cap);
            self.last_written_us = applied;
            Ok(applied)
        }
    }

    #[cfg(feature = "async")]
    struct AsyncDummySensor {
        period_us: Option<u32>,
        margin_us: u32,
        last_written_us: u32,
    }

    #[cfg(feature = "async")]
    impl AsyncBudgetCappedExposure for AsyncDummySensor {
        fn frame_period_us(&self) -> Option<u32> {
            self.period_us
        }

        fn max_exposure_us(&self, vblank_guard_us: u32) -> Option<u32> {
            let period = self.period_us?;
            Some(
                period
                    .saturating_sub(vblank_guard_us)
                    .saturating_sub(self.margin_us),
            )
        }

        async fn set_budget_capped_exposure_us_async(
            &mut self,
            desired_us: u32,
            vblank_guard_us: u32,
        ) -> Result<u32> {
            let cap = self
                .max_exposure_us(vblank_guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let applied = desired_us.min(cap);
            self.last_written_us = applied;
            Ok(applied)
        }
    }

    fn generic_ae_clamp<C: BudgetCappedExposure>(
        cam: &mut C,
        desired_us: u32,
        guard_us: u32,
    ) -> Result<u32> {
        let max_us = cam
            .max_exposure_us(guard_us)
            .ok_or(Status::INVALID_ARGUMENT)?;
        let target = if desired_us > max_us {
            max_us
        } else {
            desired_us
        };
        cam.set_budget_capped_exposure_us(target, guard_us)
    }

    #[test]
    fn budget_capped_exposure_trait_and_mut_ref_forwarding() {
        let mut sensor = SyncDummySensor {
            period_us: None,
            margin_us: 100,
            last_written_us: 0,
        };
        assert_eq!(sensor.frame_period_us(), None);
        assert_eq!(sensor.max_exposure_us(500), None);
        assert_eq!(
            generic_ae_clamp(&mut sensor, 10_000, 500),
            Err(Status::INVALID_ARGUMENT)
        );

        sensor.period_us = Some(16_666);
        let mut r: &mut SyncDummySensor = &mut sensor;
        assert_eq!(r.frame_period_us(), Some(16_666));
        assert_eq!(r.max_exposure_us(500), Some(16_066));
        assert_eq!(generic_ae_clamp(&mut r, 50_000, 500), Ok(16_066));
        assert_eq!(sensor.last_written_us, 16_066);
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_budget_capped_exposure_trait_and_mut_ref_forwarding() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let mut fut = pin!(fut);
            let mut cx = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(val) = fut.as_mut().poll(&mut cx) {
                    return val;
                }
            }
        }

        async fn generic_ae_clamp_async<C: AsyncBudgetCappedExposure>(
            cam: &mut C,
            desired_us: u32,
            guard_us: u32,
        ) -> Result<u32> {
            let max_us = cam
                .max_exposure_us(guard_us)
                .ok_or(Status::INVALID_ARGUMENT)?;
            let target = if desired_us > max_us {
                max_us
            } else {
                desired_us
            };
            cam.set_budget_capped_exposure_us_async(target, guard_us)
                .await
        }

        let mut sensor = AsyncDummySensor {
            period_us: Some(8_333),
            margin_us: 100,
            last_written_us: 0,
        };
        let mut r: &mut AsyncDummySensor = &mut sensor;
        assert_eq!(r.frame_period_us(), Some(8_333));
        assert_eq!(r.max_exposure_us(400), Some(7_833));
        assert_eq!(
            block_on(generic_ae_clamp_async(&mut r, 30_000, 400)),
            Ok(7_833)
        );
        assert_eq!(sensor.last_written_us, 7_833);
    }
}
