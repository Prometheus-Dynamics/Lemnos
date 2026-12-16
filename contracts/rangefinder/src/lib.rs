//! Generic zero-float, zero-allocation `#![no_std]` distance / Time-of-Flight rangefinder contract.
//!
//! [`DistanceSensor`] (and its opt-in `feature = "async"` [`AsyncDistanceSensor`] twin) lets
//! bare-metal firmware read millimeter distances and return-quality metadata polymorphically
//! across I2C/SPI Time-of-Flight and ultrasonic rangefinders (`vl53l1x`, etc.) without
//! floating-point codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// Measurement validity and return-quality status reported by a rangefinder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RangeStatus {
    /// Valid measurement within rated accuracy.
    #[default]
    Valid,
    /// Estimated timing sigma exceeded threshold (noisy or weak return).
    SigmaFail,
    /// Return signal amplitude fell below threshold.
    SignalFail,
    /// Target outside valid measurement range (too close, too far, or clipped).
    OutOfBounds,
    /// Sensor internal hardware or VCSEL failure.
    HardwareFail,
    /// Ambiguous phase wraparound detected on a distant target.
    WrapTargetFail,
    /// No completed sample is ready yet (non-blocking poll).
    NotReady,
    /// Unmapped device-specific raw status code.
    Unknown(u8),
}

impl RangeStatus {
    /// Returns `true` only when the measurement is [`RangeStatus::Valid`].
    pub const fn is_valid(self) -> bool {
        matches!(self, Self::Valid)
    }
}

/// One distance reading with validity status and optional return signal strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DistanceSample {
    /// Measured target distance in millimeters (`mm`).
    pub distance_mm: u16,
    /// Validity / return-quality status of this reading.
    pub status: RangeStatus,
    /// Optional return signal rate in kilo-counts per second (`kcps`).
    pub signal_kcps: Option<u16>,
}

impl DistanceSample {
    /// Returns `true` when [`status`](Self::status) is [`RangeStatus::Valid`].
    pub const fn is_valid(self) -> bool {
        self.status.is_valid()
    }

    /// Distance rounded to whole centimeters (`cm`, pure integer).
    pub const fn distance_cm(self) -> u16 {
        self.distance_mm.saturating_add(5) / 10
    }
}

/// Generic zero-float, zero-allocation synchronous distance sensor trait.
pub trait DistanceSensor {
    /// Reads one distance sample (or [`RangeStatus::NotReady`] if polling before completion).
    fn read_distance_fixed(&mut self) -> Result<DistanceSample>;
}

impl<D: DistanceSensor + ?Sized> DistanceSensor for &mut D {
    fn read_distance_fixed(&mut self) -> Result<DistanceSample> {
        (**self).read_distance_fixed()
    }
}

/// Async twin of [`DistanceSensor`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncDistanceSensor {
    /// Async counterpart to [`DistanceSensor::read_distance_fixed`].
    async fn read_distance_fixed_async(&mut self) -> Result<DistanceSample>;
}

#[cfg(feature = "async")]
impl<D: AsyncDistanceSensor + ?Sized> AsyncDistanceSensor for &mut D {
    async fn read_distance_fixed_async(&mut self) -> Result<DistanceSample> {
        (**self).read_distance_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyRangefinder(DistanceSample);

    impl DistanceSensor for DummyRangefinder {
        fn read_distance_fixed(&mut self) -> Result<DistanceSample> {
            Ok(self.0)
        }
    }

    #[test]
    fn helpers_and_blanket_mut_ref_work_without_floats() {
        let sample = DistanceSample {
            distance_mm: 1_236,
            status: RangeStatus::Valid,
            signal_kcps: Some(4_800),
        };
        assert!(sample.is_valid());
        assert_eq!(sample.distance_cm(), 124);
        assert!(!RangeStatus::SignalFail.is_valid());
        assert!(!RangeStatus::NotReady.is_valid());

        let mut dev = DummyRangefinder(sample);
        let sensor: &mut dyn DistanceSensor = &mut dev;
        assert_eq!(sensor.read_distance_fixed(), Ok(sample));
    }
}
