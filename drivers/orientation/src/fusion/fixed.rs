//! Pure-integer, zero-float gravity tilt and compass heading helpers for soft-float `#![no_std]`
//! targets (for example `riscv32imc` / `riscv32imac` MCUs displaying live attitude on dashboards
//! without pulling in software floating-point routines).
//!
//! All angles are expressed in tenths of a degree (`deg * 10`, e.g. `450` = `+45.0°`).

/// CORDIC `atan(2^-k)` table in millidegrees (`deg * 1000`, `k = 0..15`).
const CORDIC_MDEG: [i32; 15] = [
    45_000, 26_565, 14_036, 7_125, 3_576, 1_790, 895, 448, 224, 112, 56, 28, 14, 7, 3,
];

/// Gravity-derived roll and pitch in tenths of a degree (`deg * 10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TiltFixed {
    /// Roll around X in tenths of a degree (`-1800..=1800`, i.e. `-180.0°..=+180.0°`).
    pub roll_deg_x10: i16,
    /// Pitch around Y in tenths of a degree (`-900..=900`, i.e. `-90.0°..=+90.0°`).
    pub pitch_deg_x10: i16,
}

/// 3-axis Euler attitude in tenths of a degree (`deg * 10`), produced by [`ComplementaryFixed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AttitudeFixed {
    /// Roll around X in tenths of a degree (`-1800..=1800`).
    pub roll_deg_x10: i16,
    /// Pitch around Y in tenths of a degree (`-900..=900`).
    pub pitch_deg_x10: i16,
    /// Integrated yaw around Z in tenths of a degree (`-1800..=1800`, wraparound-safe).
    pub yaw_deg_x10: i16,
}

/// Default gyroscope weight in Q0.8 (`250 / 256 ≈ 0.977`; accel weight `6 / 256 ≈ 0.023`).
pub const DEFAULT_ALPHA_Q8: u8 = 250;

/// Accelerometer plausibility bounds for gravity correction (`0.5 g` .. `1.5 g` in milli-g²).
const ACCEL_MIN_NORM_SQ: u64 = 500 * 500;
const ACCEL_MAX_NORM_SQ: u64 = 1_500 * 1_500;

/// Pure-integer, zero-float 6-DOF complementary attitude filter for soft-float `#![no_std]` MCUs.
///
/// Fuses milli-g accelerometer readings (`[ax, ay, az]`) and milli-degrees-per-second gyroscope
/// readings (`[gx, gy, gz]`) over variable `dt_us` microseconds into smooth, drift-corrected
/// roll, pitch, and wraparound-safe yaw in tenths of a degree.
///
/// Internally maintains millidegree (`deg * 1000`) state so high-rate IMU steps (100–400 Hz)
/// integrate cleanly without deadband truncation. Rejects gravity correction while acceleration
/// magnitude is outside `0.5 g..=1.5 g` (impact/shaking).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComplementaryFixed {
    alpha_q8: u8,
    initialized: bool,
    roll_mdeg: i32,
    pitch_mdeg: i32,
    yaw_mdeg: i32,
}

impl Default for ComplementaryFixed {
    fn default() -> Self {
        Self::new(DEFAULT_ALPHA_Q8)
    }
}

impl ComplementaryFixed {
    /// Creates a new filter with gyroscope weight `alpha_q8` (`0..=255`, representing
    /// `alpha_q8 / 256`; accelerometer weight is `(256 - alpha_q8) / 256`).
    pub const fn new(alpha_q8: u8) -> Self {
        Self {
            alpha_q8,
            initialized: false,
            roll_mdeg: 0,
            pitch_mdeg: 0,
            yaw_mdeg: 0,
        }
    }

    /// Configured gyroscope weight in Q0.8 (`alpha_q8 / 256`).
    pub const fn alpha_q8(&self) -> u8 {
        self.alpha_q8
    }

    /// Whether the filter has been seeded by at least one sample.
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Resets attitude and clears the initialized flag so the next sample re-seeds from gravity.
    pub const fn reset(&mut self) {
        self.initialized = false;
        self.roll_mdeg = 0;
        self.pitch_mdeg = 0;
        self.yaw_mdeg = 0;
    }

    /// Sets the integrated yaw angle in tenths of a degree (wrapped to `-1800..=1800`).
    pub const fn set_yaw_deg_x10(&mut self, yaw_deg_x10: i16) {
        self.yaw_mdeg = wrap_mdeg_180(yaw_deg_x10 as i32 * 100);
    }

    /// Returns the current estimated attitude in tenths of a degree.
    pub const fn attitude(&self) -> AttitudeFixed {
        AttitudeFixed {
            roll_deg_x10: mdeg_to_deg_x10(self.roll_mdeg),
            pitch_deg_x10: mdeg_to_deg_x10(self.pitch_mdeg),
            yaw_deg_x10: mdeg_to_deg_x10(self.yaw_mdeg),
        }
    }

    /// Advances the filter by `dt_us` microseconds using integer accelerometer (`accel_mg`,
    /// milli-g) and gyroscope (`gyro_mdps`, milli-deg/s) readings, returning the updated attitude.
    ///
    /// On the first call, roll and pitch seed directly from gravity when `accel_mg` is non-zero
    /// (with `yaw = 0`).
    pub const fn update(
        &mut self,
        accel_mg: [i32; 3],
        gyro_mdps: [i32; 3],
        dt_us: u32,
    ) -> AttitudeFixed {
        if !self.initialized {
            if let Some(tilt) = tilt_from_accel_mg(accel_mg) {
                self.roll_mdeg = tilt.roll_deg_x10 as i32 * 100;
                self.pitch_mdeg = tilt.pitch_deg_x10 as i32 * 100;
                self.yaw_mdeg = 0;
                self.initialized = true;
            }
            return self.attitude();
        }

        let dt = dt_us as i64;
        let d_roll = round_div_1_000_000_i64(gyro_mdps[0] as i64 * dt);
        let d_pitch = round_div_1_000_000_i64(gyro_mdps[1] as i64 * dt);
        let d_yaw = round_div_1_000_000_i64(gyro_mdps[2] as i64 * dt);

        let roll_pred = wrap_mdeg_180(self.roll_mdeg.saturating_add(d_roll));
        let pitch_pred = clamp_i32(self.pitch_mdeg.saturating_add(d_pitch), -90_000, 90_000);
        self.yaw_mdeg = wrap_mdeg_180(self.yaw_mdeg.saturating_add(d_yaw));

        // Apply gravity correction only when total acceleration is near 1 g (0.5 g..=1.5 g).
        let ax = accel_mg[0] as i64;
        let ay = accel_mg[1] as i64;
        let az = accel_mg[2] as i64;
        let norm_sq = (ax * ax) as u64 + (ay * ay) as u64 + (az * az) as u64;
        if norm_sq >= ACCEL_MIN_NORM_SQ && norm_sq <= ACCEL_MAX_NORM_SQ {
            if let Some(tilt) = tilt_from_accel_mg(accel_mg) {
                let acc_roll = tilt.roll_deg_x10 as i32 * 100;
                let acc_pitch = tilt.pitch_deg_x10 as i32 * 100;
                let accel_w = 256i32 - self.alpha_q8 as i32;

                let err_roll = wrap_mdeg_180(acc_roll - roll_pred);
                let corr_roll = round_div_256_i32(err_roll * accel_w);
                self.roll_mdeg = wrap_mdeg_180(roll_pred + corr_roll);

                let err_pitch = acc_pitch - pitch_pred;
                let corr_pitch = round_div_256_i32(err_pitch * accel_w);
                self.pitch_mdeg = clamp_i32(pitch_pred + corr_pitch, -90_000, 90_000);
            } else {
                self.roll_mdeg = roll_pred;
                self.pitch_mdeg = pitch_pred;
            }
        } else {
            self.roll_mdeg = roll_pred;
            self.pitch_mdeg = pitch_pred;
        }

        self.attitude()
    }
}

/// Exact rounded division of a signed 64-bit value by `1_000_000` (`64 * 15_625`) using only
/// 32-bit divisions so 32-bit MCUs emit zero `__udivdi3` / `__divdi3` libcalls.
const fn round_div_1_000_000_i64(num: i64) -> i32 {
    let neg = num < 0;
    let abs = num.unsigned_abs();
    // Exact identity: floor((abs + 500_000) / (64 * 15_625)) == floor(((abs + 500_000) >> 6) / 15_625).
    let m = abs.saturating_add(500_000) >> 6;
    const D: u32 = 15_625;
    let hi = (m >> 32) as u32;
    let lo = m as u32;
    let q_hi = hi / D;
    let r_hi = hi % D;
    let mid = (r_hi << 16) | (lo >> 16);
    let q_mid = mid / D;
    let r_mid = mid % D;
    let low = (r_mid << 16) | (lo & 0xFFFF);
    let q_lo = low / D;
    let q = ((q_hi as u64) << 32) | ((q_mid as u64) << 16) | (q_lo as u64);
    let clamped = if q > i32::MAX as u64 {
        i32::MAX
    } else {
        q as i32
    };
    if neg { -clamped } else { clamped }
}

const fn round_div_256_i32(num: i32) -> i32 {
    if num >= 0 {
        (num + 128) >> 8
    } else {
        -((-num + 128) >> 8)
    }
}

const fn clamp_i32(v: i32, lo: i32, hi: i32) -> i32 {
    if v < lo {
        lo
    } else if v > hi {
        hi
    } else {
        v
    }
}

/// Wraps a millidegree angle into `(-180_000, +180_000]`.
const fn wrap_mdeg_180(angle_mdeg: i32) -> i32 {
    let mut a = angle_mdeg % 360_000;
    if a > 180_000 {
        a -= 360_000;
    } else if a <= -180_000 {
        a += 360_000;
    }
    a
}

const fn mdeg_to_deg_x10(mdeg: i32) -> i16 {
    let q = if mdeg >= 0 {
        (mdeg + 50) / 100
    } else {
        (mdeg - 50) / 100
    };
    q as i16
}

/// Pure-integer four-quadrant `atan2(y, x)` in tenths of a degree (`-1800..=1800`), accurate to
/// within `0.1°` across the full `[-180°, +180°]` circle using 15-iteration integer CORDIC.
///
/// Returns `0` when `x == 0 && y == 0`. Uses `i64` intermediates so `i32::MIN` never overflows.
pub const fn atan2_deg_x10(y: i32, x: i32) -> i16 {
    if x == 0 && y == 0 {
        return 0;
    }

    let x64 = x as i64;
    let y64 = y as i64;

    // Reduce into the right half-plane (cx >= 0) by a ±90° rotation when x < 0.
    let (mut cx, mut cy, mut angle_mdeg) = if x64 < 0 {
        if y64 >= 0 {
            (y64, -x64, 90_000i32)
        } else {
            (-y64, x64, -90_000i32)
        }
    } else {
        (x64, y64, 0i32)
    };

    // Scale up by 2^16 so right shifts up to 14 bits keep sub-LSB precision even for small inputs
    // like (1, 1), while staying far below i64::MAX (|x|, |y| <= 2^31 -> 2^47 << 2^63).
    cx <<= 16;
    cy <<= 16;

    let mut k = 0usize;
    while k < CORDIC_MDEG.len() {
        if cy > 0 {
            let nx = cx + (cy >> k);
            let ny = cy - (cx >> k);
            cx = nx;
            cy = ny;
            angle_mdeg += CORDIC_MDEG[k];
        } else if cy < 0 {
            let nx = cx - (cy >> k);
            let ny = cy + (cx >> k);
            cx = nx;
            cy = ny;
            angle_mdeg -= CORDIC_MDEG[k];
        } else {
            break;
        }
        k += 1;
    }

    // Round millidegrees to tenths of a degree.
    let deg_x10 = if angle_mdeg >= 0 {
        (angle_mdeg + 50) / 100
    } else {
        (angle_mdeg - 50) / 100
    };
    deg_x10 as i16
}

/// Pure-integer square root (`floor(sqrt(n))`), zero float and zero 64-bit division codegen.
pub const fn isqrt_u64(n: u64) -> u32 {
    // Bit-by-bit restoring algorithm: zero divisions, zero panics, exact for all u64.
    let mut rem = n;
    let mut root = 0u64;
    let mut bit = 1u64 << 62;
    while bit > rem {
        bit >>= 2;
    }
    while bit != 0 {
        let trial = root + bit;
        if rem >= trial {
            rem -= trial;
            root = (root >> 1) + bit;
        } else {
            root >>= 1;
        }
        bit >>= 2;
    }
    root as u32
}

/// Computes static gravity roll and pitch in tenths of a degree from an integer accelerometer
/// reading `[ax, ay, az]` (for example milli-g from `Qmi8658::read_fixed` or
/// `Bmi088I2c::read_fixed`), with zero float codegen.
///
/// Follows the standard aerospace/ENU convention matching `fusion::Orientation`:
/// - `roll = atan2(ay, az)` (`0°` when level with `+Z` up)
/// - `pitch = atan2(-ax, sqrt(ay^2 + az^2))`
///
/// Returns `None` if all three axes are zero.
pub const fn tilt_from_accel_mg(accel_mg: [i32; 3]) -> Option<TiltFixed> {
    let ax = accel_mg[0] as i64;
    let ay = accel_mg[1] as i64;
    let az = accel_mg[2] as i64;
    let yz_sq = (ay * ay) as u64 + (az * az) as u64;
    let norm_sq = yz_sq + (ax * ax) as u64;
    if norm_sq == 0 {
        return None;
    }
    let yz_mag = isqrt_u64(yz_sq);
    // Keep yz_mag within i32::MAX (holds for any realistic accel; clamp safely for extreme inputs).
    let yz_i32 = if yz_mag > i32::MAX as u32 {
        i32::MAX
    } else {
        yz_mag as i32
    };
    let neg_ax = if accel_mg[0] == i32::MIN {
        i32::MAX
    } else {
        -accel_mg[0]
    };
    Some(TiltFixed {
        roll_deg_x10: atan2_deg_x10(accel_mg[1], accel_mg[2]),
        pitch_deg_x10: atan2_deg_x10(neg_ax, yz_i32),
    })
}

/// Computes a 2D compass heading in `[0, 3599]` (`0.0°..=359.9°`) from horizontal magnetometer
/// components `(mag_x, mag_y)` (for example `Bmm150I2c::read_fixed` 1/16 µT counts), with zero
/// float codegen. Returns `None` if both components are zero.
pub const fn heading_deg_x10(mag_x: i32, mag_y: i32) -> Option<u16> {
    if mag_x == 0 && mag_y == 0 {
        return None;
    }
    let signed = atan2_deg_x10(mag_y, mag_x) as i32;
    let wrapped = if signed < 0 { signed + 3600 } else { signed };
    Some((wrapped % 3600) as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cordic_atan2_matches_f64_within_two_tenths_of_a_degree_over_full_circle() {
        assert_eq!(atan2_deg_x10(0, 0), 0);
        assert_eq!(atan2_deg_x10(0, 1000), 0);
        assert_eq!(atan2_deg_x10(1000, 0), 900);
        assert_eq!(atan2_deg_x10(-1000, 0), -900);
        assert_eq!(atan2_deg_x10(0, -1000), 1800);
        assert_eq!(atan2_deg_x10(1000, 1000), 450);
        assert_eq!(atan2_deg_x10(-1000, -1000), -1350);

        for deg in -179..=180 {
            let rad = f64::from(deg).to_radians();
            let x = (rad.cos() * 10_000.0) as i32;
            let y = (rad.sin() * 10_000.0) as i32;
            let got = atan2_deg_x10(y, x);
            let expected = (f64::from(y).atan2(f64::from(x)).to_degrees() * 10.0).round() as i16;
            let diff = (i32::from(got) - i32::from(expected)).abs();
            let wrapped_diff = diff.min((3600 - diff).abs());
            assert!(
                wrapped_diff <= 2,
                "deg={deg}: got={got} expected={expected} diff={wrapped_diff}"
            );
        }
    }

    #[test]
    fn tilt_and_heading_handle_cardinal_and_extreme_inputs() {
        assert_eq!(tilt_from_accel_mg([0, 0, 0]), None);
        assert_eq!(
            tilt_from_accel_mg([0, 0, 1000]),
            Some(TiltFixed {
                roll_deg_x10: 0,
                pitch_deg_x10: 0,
            })
        );
        // Tilted +45° roll (Y = +707 mg, Z = +707 mg).
        let t = tilt_from_accel_mg([0, 707, 707]).unwrap();
        assert_eq!(t.roll_deg_x10, 450);
        assert_eq!(t.pitch_deg_x10, 0);
        // Nose up +90° pitch (X = -1000 mg, Y = 0, Z = 0).
        let p = tilt_from_accel_mg([-1000, 0, 0]).unwrap();
        assert_eq!(p.pitch_deg_x10, 900);
        // Extreme i32::MIN does not panic/overflow.
        assert!(tilt_from_accel_mg([i32::MIN, i32::MIN, i32::MIN]).is_some());

        assert_eq!(heading_deg_x10(0, 0), None);
        assert_eq!(heading_deg_x10(100, 0), Some(0));
        assert_eq!(heading_deg_x10(0, 100), Some(900));
        assert_eq!(heading_deg_x10(-100, 0), Some(1800));
        assert_eq!(heading_deg_x10(0, -100), Some(2700));
    }

    #[test]
    fn complementary_fixed_matches_float_reference_and_wraps_yaw_cleanly() {
        let alpha_q8 = 245u8;
        let alpha = f64::from(alpha_q8) / 256.0;
        let dt_us = 10_000u32; // 100 Hz
        let dt_s = 0.01f64;

        let mut fixed = ComplementaryFixed::new(alpha_q8);
        // Seed at level [0, 0, 1000 mg].
        let a0 = fixed.update([0, 0, 1000], [0, 0, 0], dt_us);
        assert_eq!(
            a0,
            AttitudeFixed {
                roll_deg_x10: 0,
                pitch_deg_x10: 0,
                yaw_deg_x10: 0,
            }
        );

        // Simulate 2 seconds of smooth roll ramp + gyro bias, comparing to float reference.
        let mut ref_roll = 0.0f64;
        let mut ref_pitch = 0.0f64;
        let mut ref_yaw = 0.0f64;
        for step in 0..200 {
            let target_roll = 30.0 * (f64::from(step) / 200.0);
            let target_pitch = -15.0 * (f64::from(step) / 200.0);
            let rad_r = target_roll.to_radians();
            let rad_p = target_pitch.to_radians();
            let ax = (-rad_p.sin() * 1000.0).round() as i32;
            let ay = (rad_p.cos() * rad_r.sin() * 1000.0).round() as i32;
            let az = (rad_p.cos() * rad_r.cos() * 1000.0).round() as i32;
            // Include +2 deg/s gyro bias on roll to verify drift correction, +100 deg/s yaw.
            let gx_mdps = 17_000;
            let gy_mdps = -7_500;
            let gz_mdps = 100_000;

            let got = fixed.update([ax, ay, az], [gx_mdps, gy_mdps, gz_mdps], dt_us);

            let acc_r = f64::from(ay).atan2(f64::from(az)).to_degrees();
            let acc_p = f64::from(-ax)
                .atan2(f64::from(ay).hypot(f64::from(az)))
                .to_degrees();
            ref_roll =
                alpha * (ref_roll + (f64::from(gx_mdps) / 1000.0) * dt_s) + (1.0 - alpha) * acc_r;
            ref_pitch =
                alpha * (ref_pitch + (f64::from(gy_mdps) / 1000.0) * dt_s) + (1.0 - alpha) * acc_p;
            ref_yaw += (f64::from(gz_mdps) / 1000.0) * dt_s;
            while ref_yaw > 180.0 {
                ref_yaw -= 360.0;
            }
            while ref_yaw <= -180.0 {
                ref_yaw += 360.0;
            }

            assert!(
                (f64::from(got.roll_deg_x10) / 10.0 - ref_roll).abs() < 0.3,
                "step {step}: roll got={} ref={ref_roll}",
                got.roll_deg_x10
            );
            assert!(
                (f64::from(got.pitch_deg_x10) / 10.0 - ref_pitch).abs() < 0.3,
                "step {step}: pitch got={} ref={ref_pitch}",
                got.pitch_deg_x10
            );
            let yaw_diff = (f64::from(got.yaw_deg_x10) / 10.0 - ref_yaw).abs();
            let yaw_err = yaw_diff.min((360.0 - yaw_diff).abs());
            assert!(
                yaw_err < 0.2,
                "step {step}: yaw got={} ref={ref_yaw}",
                got.yaw_deg_x10
            );
        }

        // High-g shake (> 1.5 g) ignores bogus accel tilt and keeps pure gyro prediction.
        let before = fixed.attitude();
        let after_shake = fixed.update([0, 3000, 0], [0, 0, 0], dt_us);
        assert_eq!(after_shake.roll_deg_x10, before.roll_deg_x10);
        assert_eq!(after_shake.pitch_deg_x10, before.pitch_deg_x10);
    }

    #[test]
    fn round_div_1_000_000_matches_exact_64bit_division() {
        for &val in &[
            0i64,
            499_999,
            500_000,
            1_000_000,
            -499_999,
            -500_000,
            -1_499_999,
            -1_500_000,
            2_000_000_000_000,
            -2_000_000_000_000,
            123_456_789_012_345,
            -123_456_789_012_345,
        ] {
            let expected = if val >= 0 {
                (val + 500_000) / 1_000_000
            } else {
                (val - 500_000) / 1_000_000
            };
            assert_eq!(round_div_1_000_000_i64(val), expected as i32, "val={val}");
        }
    }
}
