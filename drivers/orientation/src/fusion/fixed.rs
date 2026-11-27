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

/// Pure-integer square root (`floor(sqrt(n))`), zero float codegen.
pub const fn isqrt_u64(n: u64) -> u32 {
    if n == 0 {
        return 0;
    }
    let mut x = 1u64 << ((64 - n.leading_zeros()).div_ceil(2));
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x as u32;
        }
        x = next;
    }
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
}
