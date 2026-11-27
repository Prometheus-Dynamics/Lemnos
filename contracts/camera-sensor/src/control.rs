//! Generic zero-allocation `#![no_std]` sensor control traits for bare-metal streaming and
//! auto-exposure loops.
//!
//! Unlike the wire-level [`crate::CameraSensor`] contract (which speaks sensor-native register
//! units to the daemon), [`CameraControl`] and its opt-in [`AsyncCameraControl`] twin accept
//! sensor-agnostic physical units (microseconds, Q8.8 gain multiplier, tenths of a hertz) so
//! bare-metal AE/AWB and capture loops can operate generically across sensors without knowing
//! per-chip register maps.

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
