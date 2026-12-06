//! Canonical cross-plugin wire structs shared by `type_key` across Daedalus plugins.

use daedalus_derive::{Type, WireForm};

/// Six-axis IMU + die temperature sample in SI units (`m/s²`, `rad/s`, `°C`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:imu_sample")]
pub struct ImuSample {
    pub timestamp_ns: u64,
    pub ax: f64,
    pub ay: f64,
    pub az: f64,
    pub gx: f64,
    pub gy: f64,
    pub gz: f64,
    pub temp_c: f64,
    pub valid: bool,
}

/// Fused orientation sample: unit quaternion `[qw, qx, qy, qz]` and Euler angles in radians.
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:orientation")]
pub struct OrientationSample {
    pub timestamp_ns: u64,
    pub qw: f64,
    pub qx: f64,
    pub qy: f64,
    pub qz: f64,
    pub roll: f64,
    pub pitch: f64,
    pub yaw: f64,
    pub valid: bool,
}

/// Three-axis magnetometer sample in microtesla (`µT`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:magnetometer")]
pub struct MagSample {
    pub timestamp_ns: u64,
    pub mx: f64,
    pub my: f64,
    pub mz: f64,
    pub valid: bool,
}

/// Power rail measurement (`V`, `A`, `W`, `°C`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:power_sample")]
pub struct PowerSample {
    pub timestamp_ns: u64,
    pub voltage_v: f64,
    pub current_a: f64,
    pub power_w: f64,
    pub temp_c: f64,
    pub valid: bool,
}

/// Thermal zone temperature sample in degrees Celsius (`°C`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Type, WireForm)]
#[type_key("lemnos:thermal_sample")]
pub struct ThermalSample {
    pub timestamp_ns: u64,
    pub temp_c: f64,
    pub valid: bool,
}

/// Converts intrinsic ZYX Euler angles `(roll, pitch, yaw)` in radians to a unit quaternion
/// `(qw, qx, qy, qz)` matching `lemnos-driver-orientation`'s `Quat::from_euler_rad`.
pub(crate) fn euler_to_quat(roll: f64, pitch: f64, yaw: f64) -> (f64, f64, f64, f64) {
    let (sr, cr) = (roll * 0.5).sin_cos();
    let (sp, cp) = (pitch * 0.5).sin_cos();
    let (sy, cy) = (yaw * 0.5).sin_cos();
    (
        cr * cp * cy + sr * sp * sy,
        sr * cp * cy - cr * sp * sy,
        cr * sp * cy + sr * cp * sy,
        cr * cp * sy - sr * sp * cy,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use daedalus_types::WireForm;

    fn roundtrip<T: WireForm>(value: &T) -> T {
        let mut buf = [0u8; 256];
        let n = value.write_cell(&mut buf);
        T::read_cell(&buf[..n]).expect("read_cell")
    }

    #[test]
    fn wire_form_roundtrips_all_five_sample_types() {
        let imu = ImuSample {
            timestamp_ns: 123_456_789,
            ax: 0.1,
            ay: -0.2,
            az: 9.81,
            gx: 0.01,
            gy: -0.02,
            gz: 0.03,
            temp_c: 34.5,
            valid: true,
        };
        assert_eq!(roundtrip(&imu), imu);

        let (qw, qx, qy, qz) = euler_to_quat(0.1, -0.2, 0.3);
        let norm2 = qw * qw + qx * qx + qy * qy + qz * qz;
        assert!((norm2 - 1.0).abs() < 1e-12, "unit norm: {norm2}");
        let ori = OrientationSample {
            timestamp_ns: 99,
            qw,
            qx,
            qy,
            qz,
            roll: 0.1,
            pitch: -0.2,
            yaw: 0.3,
            valid: true,
        };
        assert_eq!(roundtrip(&ori), ori);

        let mag = MagSample {
            timestamp_ns: 42,
            mx: 22.5,
            my: -15.2,
            mz: 41.8,
            valid: true,
        };
        assert_eq!(roundtrip(&mag), mag);

        let pwr = PowerSample {
            timestamp_ns: 77,
            voltage_v: 5.12,
            current_a: 0.45,
            power_w: 2.304,
            temp_c: 38.0,
            valid: true,
        };
        assert_eq!(roundtrip(&pwr), pwr);

        let therm = ThermalSample {
            timestamp_ns: 88,
            temp_c: 44.25,
            valid: true,
        };
        assert_eq!(roundtrip(&therm), therm);
    }
}
