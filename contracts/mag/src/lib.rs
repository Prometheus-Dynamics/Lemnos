//! Generic zero-float, zero-allocation `#![no_std]` 3-axis magnetometer contract.
//!
//! [`Mag3Axis`] (and its opt-in `feature = "async"` [`AsyncMag3Axis`] twin) provides fixed-point
//! 3-axis magnetic flux density readings across I2C/SPI magnetometers (`bmm150`, `mmc5603`, etc.)
//! without floating-point codegen or heap allocation.
//!
//! Field components are stored in signed integer nanotesla (`mag_nt: [i32; 3]`, where
//! `1_000 nT = 1 µT`, `50_000 nT = 50 µT`, and `±30 Gauss = ±3_000_000 nT`), with a pure-integer
//! [`MagSample::mag_ut_x10`] helper for tenths of a microtesla (`0.1 µT`).

#![no_std]

pub use lemnos_core::{Result, Status};

/// One coherent 3-axis magnetic flux density sample in integer nanotesla (`nT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MagSample {
    /// Magnetic flux density `[x, y, z]` in nanotesla (`1_000` = `1.000 µT`, `100` = `0.1 µT`).
    pub mag_nt: [i32; 3],
}

impl MagSample {
    /// Constructs a sample from `[x, y, z]` in tenths of a microtesla (`0.1 µT`, i.e., `100 nT`).
    pub const fn from_ut_x10(mag_ut_x10: [i32; 3]) -> Self {
        Self {
            mag_nt: [
                mag_ut_x10[0].saturating_mul(100),
                mag_ut_x10[1].saturating_mul(100),
                mag_ut_x10[2].saturating_mul(100),
            ],
        }
    }

    /// Converts `[x, y, z]` from nanotesla to rounded tenths of a microtesla (`0.1 µT`).
    pub const fn mag_ut_x10(self) -> [i32; 3] {
        [
            round_div_100_i32(self.mag_nt[0]),
            round_div_100_i32(self.mag_nt[1]),
            round_div_100_i32(self.mag_nt[2]),
        ]
    }
}

/// Signed half-away-from-zero division by `100` using overflow-free 32-bit unsigned arithmetic.
const fn round_div_100_i32(n: i32) -> i32 {
    let mag = n.unsigned_abs();
    let q = (mag / 100) + if mag % 100 >= 50 { 1 } else { 0 };
    if n < 0 { -(q as i32) } else { q as i32 }
}

/// Generic zero-float, zero-allocation synchronous 3-axis magnetometer trait.
pub trait Mag3Axis {
    /// Reads one coherent 3-axis magnetic sample in nanotesla (`nT`).
    fn read_mag_fixed(&mut self) -> Result<MagSample>;
}

impl<M: Mag3Axis + ?Sized> Mag3Axis for &mut M {
    fn read_mag_fixed(&mut self) -> Result<MagSample> {
        (**self).read_mag_fixed()
    }
}

/// Async twin of [`Mag3Axis`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncMag3Axis {
    /// Async counterpart to [`Mag3Axis::read_mag_fixed`].
    async fn read_mag_fixed_async(&mut self) -> Result<MagSample>;
}

#[cfg(feature = "async")]
impl<M: AsyncMag3Axis + ?Sized> AsyncMag3Axis for &mut M {
    async fn read_mag_fixed_async(&mut self) -> Result<MagSample> {
        (**self).read_mag_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyMag(MagSample);

    impl Mag3Axis for DummyMag {
        fn read_mag_fixed(&mut self) -> Result<MagSample> {
            Ok(self.0)
        }
    }

    #[test]
    fn converts_nt_and_ut_x10_cleanly() {
        let s = MagSample {
            mag_nt: [49_950, -25_049, 12_350],
        };
        assert_eq!(s.mag_ut_x10(), [500, -250, 124]);
        assert_eq!(
            MagSample::from_ut_x10([500, -250, 124]),
            MagSample {
                mag_nt: [50_000, -25_000, 12_400],
            }
        );
        assert_eq!(
            MagSample {
                mag_nt: [i32::MAX, i32::MIN, 0],
            }
            .mag_ut_x10(),
            [21_474_836, -21_474_836, 0]
        );
    }

    #[test]
    fn blanket_mut_ref_forwards_mag3axis() {
        let expected = MagSample {
            mag_nt: [10_000, -20_000, 30_000],
        };
        let mut dev = DummyMag(expected);
        let mag: &mut dyn Mag3Axis = &mut dev;
        assert_eq!(mag.read_mag_fixed(), Ok(expected));
    }
}
