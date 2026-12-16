//! Generic zero-float, zero-allocation `#![no_std]` 6-DOF inertial measurement unit (IMU)
//! contract for bare-metal firmware.
//!
//! [`Imu6Dof`] (and its opt-in `feature = "async"` [`AsyncImu6Dof`] twin) returns fixed-point
//! integer telemetry (`accel_mg`, `gyro_mdps`, `temp_c_x100`) so sensor-fusion filters (such as
//! `ComplementaryFixed`) and control loops can poll any 6-axis IMU (`qmi8658`, `bmi088`, etc.)
//! polymorphically without soft-float codegen or heap allocation.

#![no_std]

pub use lemnos_core::{Result, Status};

/// One coherent 6-axis + die-temperature IMU reading in pure integer fixed-point units (zero
/// float).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImuFixedSample {
    /// Linear acceleration `[x, y, z]` in milli-g (`1000` = `1.000 g`).
    pub accel_mg: [i32; 3],
    /// Angular rate `[x, y, z]` in milli-degrees per second (`1000` = `1.000 deg/s`).
    pub gyro_mdps: [i32; 3],
    /// Die temperature in hundredths of a degree Celsius (`2525` = `+25.25 °C`).
    pub temp_c_x100: i16,
}

impl ImuFixedSample {
    /// Die temperature rounded to the nearest tenth of a degree Celsius (`253` = `+25.3 °C`).
    pub const fn temp_c_x10(self) -> i16 {
        let c = self.temp_c_x100 as i32;
        if c >= 0 {
            ((c + 5) / 10) as i16
        } else {
            ((c - 5) / 10) as i16
        }
    }
}

/// Generic zero-allocation synchronous 6-DOF fixed-point IMU trait.
pub trait Imu6Dof {
    /// Reads one coherent 6-axis + die-temperature sample in fixed-point integer units.
    fn read_imu_fixed(&mut self) -> Result<ImuFixedSample>;
}

impl<M: Imu6Dof + ?Sized> Imu6Dof for &mut M {
    fn read_imu_fixed(&mut self) -> Result<ImuFixedSample> {
        (**self).read_imu_fixed()
    }
}

/// Async twin of [`Imu6Dof`] for interrupt- or DMA-driven I2C/SPI hosts.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncImu6Dof {
    /// Async counterpart to [`Imu6Dof::read_imu_fixed`].
    async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample>;
}

#[cfg(feature = "async")]
impl<M: AsyncImu6Dof + ?Sized> AsyncImu6Dof for &mut M {
    async fn read_imu_fixed_async(&mut self) -> Result<ImuFixedSample> {
        (**self).read_imu_fixed_async().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_rounding_handles_positive_and_negative_values() {
        let pos = ImuFixedSample {
            temp_c_x100: 2525,
            ..Default::default()
        };
        assert_eq!(pos.temp_c_x10(), 253);

        let neg = ImuFixedSample {
            temp_c_x100: -125,
            ..Default::default()
        };
        assert_eq!(neg.temp_c_x10(), -13);
    }
}
