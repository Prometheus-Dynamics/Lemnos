//! Generic zero-allocation `#![no_std]` audio codec control contract.
//!
//! [`AudioCodec`] (and its opt-in `feature = "async"` [`AsyncAudioCodec`] twin) provides
//! board-agnostic playback/capture volume, mute, sample-rate, and power-state control across
//! I2C/SPI audio codecs (`es8311`, etc.) without heap allocation or floating-point arithmetic.
//!
//! Volumes are expressed in tenths of a decibel (`db_x10: i16`, where `0` = `0.0 dB` unity gain,
//! `-60` = `-6.0 dB`, `+60` = `+6.0 dB`). Each driver clamps and quantizes to its hardware step
//! size and returns the actual applied value.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Coarse power state of an audio codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PowerState {
    /// Normal active operation (analog and digital audio paths enabled).
    On,
    /// Low-power standby (outputs quiet, register configuration preserved).
    Standby,
}

/// Generic zero-allocation synchronous audio codec control trait.
pub trait AudioCodec {
    /// Sets playback (DAC) digital volume in tenths of a decibel (`0` = `0.0 dB`), clamping and
    /// quantizing to the codec's native step size. Returns the actual applied volume in `0.1 dB`.
    fn set_playback_volume_db_x10(&mut self, db_x10: i16) -> Result<i16>;

    /// Reads the current playback (DAC) digital volume in tenths of a decibel.
    fn playback_volume_db_x10(&mut self) -> Result<i16>;

    /// Mutes (`true`) or unmutes (`false`) the playback (DAC) path.
    fn set_playback_mute(&mut self, muted: bool) -> Result<()>;

    /// Sets capture (ADC) digital volume in tenths of a decibel (`0` = `0.0 dB`), returning the
    /// actual applied volume in `0.1 dB`.
    ///
    /// Playback-only codecs may leave the default `Err(Status::NOT_SUPPORTED)`.
    fn set_capture_volume_db_x10(&mut self, _db_x10: i16) -> Result<i16> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Reads the current capture (ADC) digital volume in tenths of a decibel.
    ///
    /// Playback-only codecs may leave the default `Err(Status::NOT_SUPPORTED)`.
    fn capture_volume_db_x10(&mut self) -> Result<i16> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Mutes (`true`) or unmutes (`false`) the capture (ADC) path.
    ///
    /// Playback-only codecs may leave the default `Err(Status::NOT_SUPPORTED)`.
    fn set_capture_mute(&mut self, _muted: bool) -> Result<()> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Configures the codec's audio sample rate in Hz (for example `16_000`, `44_100`, `48_000`).
    ///
    /// Returns the actual applied sample rate in Hz, `Err(Status::INVALID_ARGUMENT)` for `0`,
    /// or `Err(Status::NOT_SUPPORTED)` when the active master clock cannot divide to `rate_hz`.
    fn set_sample_rate_hz(&mut self, rate_hz: u32) -> Result<u32>;

    /// Transitions the codec between [`PowerState::On`] and [`PowerState::Standby`].
    fn set_power_state(&mut self, state: PowerState) -> Result<()>;
}

impl<C: AudioCodec + ?Sized> AudioCodec for &mut C {
    fn set_playback_volume_db_x10(&mut self, db_x10: i16) -> Result<i16> {
        (**self).set_playback_volume_db_x10(db_x10)
    }

    fn playback_volume_db_x10(&mut self) -> Result<i16> {
        (**self).playback_volume_db_x10()
    }

    fn set_playback_mute(&mut self, muted: bool) -> Result<()> {
        (**self).set_playback_mute(muted)
    }

    fn set_capture_volume_db_x10(&mut self, db_x10: i16) -> Result<i16> {
        (**self).set_capture_volume_db_x10(db_x10)
    }

    fn capture_volume_db_x10(&mut self) -> Result<i16> {
        (**self).capture_volume_db_x10()
    }

    fn set_capture_mute(&mut self, muted: bool) -> Result<()> {
        (**self).set_capture_mute(muted)
    }

    fn set_sample_rate_hz(&mut self, rate_hz: u32) -> Result<u32> {
        (**self).set_sample_rate_hz(rate_hz)
    }

    fn set_power_state(&mut self, state: PowerState) -> Result<()> {
        (**self).set_power_state(state)
    }
}

/// Async twin of [`AudioCodec`] for interrupt- or DMA-driven control buses.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncAudioCodec {
    /// Async counterpart to [`AudioCodec::set_playback_volume_db_x10`].
    async fn set_playback_volume_db_x10_async(&mut self, db_x10: i16) -> Result<i16>;

    /// Async counterpart to [`AudioCodec::playback_volume_db_x10`].
    async fn playback_volume_db_x10_async(&mut self) -> Result<i16>;

    /// Async counterpart to [`AudioCodec::set_playback_mute`].
    async fn set_playback_mute_async(&mut self, muted: bool) -> Result<()>;

    /// Async counterpart to [`AudioCodec::set_capture_volume_db_x10`].
    async fn set_capture_volume_db_x10_async(&mut self, _db_x10: i16) -> Result<i16> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Async counterpart to [`AudioCodec::capture_volume_db_x10`].
    async fn capture_volume_db_x10_async(&mut self) -> Result<i16> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Async counterpart to [`AudioCodec::set_capture_mute`].
    async fn set_capture_mute_async(&mut self, _muted: bool) -> Result<()> {
        Err(Status::NOT_SUPPORTED)
    }

    /// Async counterpart to [`AudioCodec::set_sample_rate_hz`].
    async fn set_sample_rate_hz_async(&mut self, rate_hz: u32) -> Result<u32>;

    /// Async counterpart to [`AudioCodec::set_power_state`].
    async fn set_power_state_async(&mut self, state: PowerState) -> Result<()>;
}

#[cfg(feature = "async")]
impl<C: AsyncAudioCodec + ?Sized> AsyncAudioCodec for &mut C {
    async fn set_playback_volume_db_x10_async(&mut self, db_x10: i16) -> Result<i16> {
        (**self).set_playback_volume_db_x10_async(db_x10).await
    }

    async fn playback_volume_db_x10_async(&mut self) -> Result<i16> {
        (**self).playback_volume_db_x10_async().await
    }

    async fn set_playback_mute_async(&mut self, muted: bool) -> Result<()> {
        (**self).set_playback_mute_async(muted).await
    }

    async fn set_capture_volume_db_x10_async(&mut self, db_x10: i16) -> Result<i16> {
        (**self).set_capture_volume_db_x10_async(db_x10).await
    }

    async fn capture_volume_db_x10_async(&mut self) -> Result<i16> {
        (**self).capture_volume_db_x10_async().await
    }

    async fn set_capture_mute_async(&mut self, muted: bool) -> Result<()> {
        (**self).set_capture_mute_async(muted).await
    }

    async fn set_sample_rate_hz_async(&mut self, rate_hz: u32) -> Result<u32> {
        (**self).set_sample_rate_hz_async(rate_hz).await
    }

    async fn set_power_state_async(&mut self, state: PowerState) -> Result<()> {
        (**self).set_power_state_async(state).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyCodec {
        vol_db_x10: i16,
        muted: bool,
        rate_hz: u32,
        power: PowerState,
    }

    impl AudioCodec for DummyCodec {
        fn set_playback_volume_db_x10(&mut self, db_x10: i16) -> Result<i16> {
            self.vol_db_x10 = db_x10.clamp(-600, 0);
            Ok(self.vol_db_x10)
        }

        fn playback_volume_db_x10(&mut self) -> Result<i16> {
            Ok(self.vol_db_x10)
        }

        fn set_playback_mute(&mut self, muted: bool) -> Result<()> {
            self.muted = muted;
            Ok(())
        }

        fn set_sample_rate_hz(&mut self, rate_hz: u32) -> Result<u32> {
            if rate_hz == 0 {
                return Err(Status::INVALID_ARGUMENT);
            }
            self.rate_hz = rate_hz;
            Ok(rate_hz)
        }

        fn set_power_state(&mut self, state: PowerState) -> Result<()> {
            self.power = state;
            Ok(())
        }
    }

    #[test]
    fn blanket_mut_ref_and_default_capture_methods_work() {
        let mut dev = DummyCodec {
            vol_db_x10: 0,
            muted: false,
            rate_hz: 48_000,
            power: PowerState::On,
        };
        let codec: &mut dyn AudioCodec = &mut dev;
        assert_eq!(codec.set_playback_volume_db_x10(-120), Ok(-120));
        assert_eq!(codec.playback_volume_db_x10(), Ok(-120));
        codec.set_playback_mute(true).unwrap();
        assert_eq!(codec.set_sample_rate_hz(16_000), Ok(16_000));
        codec.set_power_state(PowerState::Standby).unwrap();
        assert_eq!(
            codec.set_capture_volume_db_x10(0),
            Err(Status::NOT_SUPPORTED)
        );
        assert_eq!(codec.capture_volume_db_x10(), Err(Status::NOT_SUPPORTED));
        assert_eq!(codec.set_capture_mute(true), Err(Status::NOT_SUPPORTED));
    }
}
