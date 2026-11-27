//! Generic zero-float, zero-allocation `#![no_std]` 3-axis accelerometer contract.
//!
//! [`Accelerometer`] (and its opt-in `feature = "async"` [`AsyncAccelerometer`] twin) provides
//! fixed-point 3-axis linear acceleration readings across I2C/SPI accelerometers without
//! floating-point codegen, 64-bit integer division, or heap allocation.
//!
//! Components are stored in signed integer milli-g (`accel_mg: [i32; 3]`, where `1_000` =
//! `1.000 g`), with pure 32-bit integer conversion to millimetres per second squared via
//! [`AccelSample::accel_mm_s2`].

#![no_std]
#![forbid(unsafe_code)]

pub use lemnos_core::{Result, Status};

/// Exact numerator for standard gravity `g = 9.80665 m/s² = 196_133 / 20_000 mm/s² per mg`.
const GRAVITY_NUM: u32 = 196_133;
/// Exact denominator for standard gravity `g = 9.80665 m/s² = 196_133 / 20_000 mm/s² per mg`.
const GRAVITY_DEN: u32 = 20_000;

/// One coherent 3-axis linear acceleration sample in integer milli-g (`mg`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccelSample {
    /// Linear acceleration `[x, y, z]` in milli-g (`1_000` = `1.000 g`).
    pub accel_mg: [i32; 3],
}

impl AccelSample {
    /// Constructs a sample from `[x, y, z]` linear acceleration in milli-g (`1_000` = `1.000 g`).
    pub const fn from_mg(accel_mg: [i32; 3]) -> Self {
        Self { accel_mg }
    }

    /// Converts `[x, y, z]` from milli-g (`mg`) to rounded millimetres per second squared
    /// (`mm/s²`) using standard gravity `g = 9.80665 m/s²`.
    ///
    /// Uses pure 32-bit unsigned arithmetic with half-away-from-zero rounding and saturates to
    /// `i32::MIN..=i32::MAX` for extreme out-of-range inputs.
    pub const fn accel_mm_s2(self) -> [i32; 3] {
        [
            mg_to_mm_s2(self.accel_mg[0]),
            mg_to_mm_s2(self.accel_mg[1]),
            mg_to_mm_s2(self.accel_mg[2]),
        ]
    }
}

/// Converts milli-g to `mm/s²` (`round(mg * 196_133 / 20_000)`) using overflow-free 32-bit
/// arithmetic with zero 64-bit divisions.
///
/// Maximum intermediate value for the remainder term:
/// `19_999 * 196_133 + 10_000 = 3_922_473_867 < u32::MAX`.
const fn mg_to_mm_s2(mg: i32) -> i32 {
    let mag = mg.unsigned_abs();
    let q = mag / GRAVITY_DEN;
    let r = mag % GRAVITY_DEN;
    let rem_part = (r * GRAVITY_NUM + (GRAVITY_DEN / 2)) / GRAVITY_DEN;
    let total = q.saturating_mul(GRAVITY_NUM).saturating_add(rem_part);

    if mg < 0 {
        if total >= i32::MIN.unsigned_abs() {
            i32::MIN
        } else {
            -(total as i32)
        }
    } else if total >= i32::MAX as u32 {
        i32::MAX
    } else {
        total as i32
    }
}

/// Generic zero-float, zero-allocation synchronous 3-axis accelerometer trait.
pub trait Accelerometer {
    /// Reads one coherent 3-axis linear acceleration sample in milli-g (`mg`).
    fn read_accel_fixed(&mut self) -> Result<AccelSample>;
}

impl<A: Accelerometer + ?Sized> Accelerometer for &mut A {
    fn read_accel_fixed(&mut self) -> Result<AccelSample> {
        (**self).read_accel_fixed()
    }
}

/// Async twin of [`Accelerometer`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncAccelerometer {
    /// Async counterpart to [`Accelerometer::read_accel_fixed`].
    async fn read_accel_fixed_async(&mut self) -> Result<AccelSample>;
}

#[cfg(feature = "async")]
impl<A: AsyncAccelerometer + ?Sized> AsyncAccelerometer for &mut A {
    async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
        (**self).read_accel_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyAccel {
        sample: AccelSample,
        fail: Option<Status>,
    }

    impl DummyAccel {
        const fn new(sample: AccelSample) -> Self {
            Self { sample, fail: None }
        }
    }

    impl Accelerometer for DummyAccel {
        fn read_accel_fixed(&mut self) -> Result<AccelSample> {
            if let Some(status) = self.fail {
                return Err(status);
            }
            Ok(self.sample)
        }
    }

    #[cfg(feature = "async")]
    impl AsyncAccelerometer for DummyAccel {
        async fn read_accel_fixed_async(&mut self) -> Result<AccelSample> {
            self.read_accel_fixed()
        }
    }

    #[test]
    fn converts_mg_to_mm_s2_and_saturates_cleanly() {
        assert_eq!(
            AccelSample::from_mg([0, 1_000, -1_000]).accel_mm_s2(),
            [0, 9_807, -9_807]
        );
        // 1 mg = 9.80665 mm/s² -> rounds half away from zero to ±10.
        assert_eq!(
            AccelSample::from_mg([1, -1, 100]).accel_mm_s2(),
            [10, -10, 981]
        );
        // Exact multiple of 20_000 mg (20 g): 20_000 * 9.80665 = 196_133 exact.
        assert_eq!(
            AccelSample::from_mg([20_000, -20_000, 16_000]).accel_mm_s2(),
            [196_133, -196_133, 156_906]
        );
        // Near-saturation exact boundary and full saturation at i32::MAX / i32::MIN.
        assert_eq!(
            AccelSample::from_mg([218_982_389, -218_982_389, 218_982_390]).accel_mm_s2(),
            [2_147_483_645, -2_147_483_645, i32::MAX]
        );
        assert_eq!(
            AccelSample::from_mg([i32::MAX, i32::MIN, 0]).accel_mm_s2(),
            [i32::MAX, i32::MIN, 0]
        );
    }

    #[test]
    fn blanket_mut_ref_forwards_accelerometer() {
        let expected = AccelSample::from_mg([120, -456, 1_000]);
        let mut dev = DummyAccel::new(expected);
        {
            let mut accel: &mut dyn Accelerometer = &mut dev;
            assert_eq!(accel.read_accel_fixed(), Ok(expected));
            let nested = &mut accel;
            assert_eq!(nested.read_accel_fixed(), Ok(expected));
        }

        dev.fail = Some(Status::IO);
        let accel: &mut dyn Accelerometer = &mut dev;
        assert_eq!(accel.read_accel_fixed(), Err(Status::IO));
    }

    #[cfg(feature = "async")]
    #[test]
    fn blanket_mut_ref_forwards_async_accelerometer() {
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

        async fn read_via_trait<A: AsyncAccelerometer>(mut accel: A) -> Result<AccelSample> {
            accel.read_accel_fixed_async().await
        }

        let expected = AccelSample::from_mg([-250, 500, 996]);
        let mut dev = DummyAccel::new(expected);
        assert_eq!(block_on(read_via_trait(&mut dev)), Ok(expected));

        dev.fail = Some(Status::BUSY);
        assert_eq!(block_on(read_via_trait(&mut dev)), Err(Status::BUSY));
    }
}
