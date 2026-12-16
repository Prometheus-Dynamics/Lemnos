//! How the chip sits on the board: the rotation that takes the chip's axes to the board's.
//!
//! A chip is soldered square to its board, so the rotation is a whole number of quarter turns
//! about each axis. It is then a matrix of 0, 1 and -1, and a sample turned by it is exact: each
//! board axis is one chip axis, its sign perhaps changed.

/// The rotation from the chip's axes to the board's, `v_board = M v_chip`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mount([[i8; 3]; 3]);

impl Mount {
    /// The chip's axes are the board's.
    pub(crate) const IDENTITY: Mount = Mount([[1, 0, 0], [0, 1, 0], [0, 0, 1]]);

    /// The ZYX rotation `Rz(yaw) Ry(pitch) Rx(roll)`, angles in degrees, the convention of the
    /// orientation driver's `mount_*_deg`. `None` unless each angle is a whole number of quarter
    /// turns.
    pub(crate) fn from_degrees(roll: f64, pitch: f64, yaw: f64) -> Option<Mount> {
        let (cr, sr) = quarter(roll)?;
        let (cp, sp) = quarter(pitch)?;
        let (cy, sy) = quarter(yaw)?;
        let rx = [[1, 0, 0], [0, cr, -sr], [0, sr, cr]];
        let ry = [[cp, 0, sp], [0, 1, 0], [-sp, 0, cp]];
        let rz = [[cy, -sy, 0], [sy, cy, 0], [0, 0, 1]];
        Some(Mount(product(rz, product(ry, rx))))
    }

    /// `v` in the board's axes.
    #[inline(always)]
    pub(crate) fn apply(&self, v: [f32; 3]) -> [f32; 3] {
        core::array::from_fn(|i| {
            let row = self.0[i];
            row[0] as f32 * v[0] + row[1] as f32 * v[1] + row[2] as f32 * v[2]
        })
    }
}

/// The cosine and sine of `degrees`, a whole number of quarter turns; `None` otherwise.
fn quarter(degrees: f64) -> Option<(i8, i8)> {
    if !degrees.is_finite() || degrees % 90.0 != 0.0 || degrees.abs() > 3600.0 {
        return None;
    }
    // In range and whole, so the cast is exact.
    Some(match ((degrees / 90.0) as i64).rem_euclid(4) {
        0 => (1, 0),
        1 => (0, 1),
        2 => (-1, 0),
        _ => (0, -1),
    })
}

fn product(a: [[i8; 3]; 3], b: [[i8; 3]; 3]) -> [[i8; 3]; 3] {
    core::array::from_fn(|i| core::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pitch_of_minus_90_puts_the_chips_x_up_and_its_z_back() {
        let m = Mount::from_degrees(0.0, -90.0, 0.0).unwrap();
        assert_eq!(m.apply([1.0, 0.0, 0.0]), [0.0, 0.0, 1.0]);
        assert_eq!(m.apply([0.0, 1.0, 0.0]), [0.0, 1.0, 0.0]);
        assert_eq!(m.apply([0.0, 0.0, 1.0]), [-1.0, 0.0, 0.0]);
    }

    #[test]
    fn the_angles_are_applied_roll_then_pitch_then_yaw() {
        // Roll 90 takes y to z; yaw 90 then takes x to y. Applied the other way round, y would go
        // to -x first and stay level.
        let m = Mount::from_degrees(90.0, 0.0, 90.0).unwrap();
        assert_eq!(m.apply([0.0, 1.0, 0.0]), [0.0, 0.0, 1.0]);
        assert_eq!(m.apply([1.0, 0.0, 0.0]), [0.0, 1.0, 0.0]);
    }

    #[test]
    fn zero_is_the_identity_and_a_full_turn_is_too() {
        assert_eq!(Mount::from_degrees(0.0, 0.0, 0.0), Some(Mount::IDENTITY));
        assert_eq!(
            Mount::from_degrees(360.0, -720.0, 0.0),
            Some(Mount::IDENTITY)
        );
    }

    #[test]
    fn only_quarter_turns_are_taken() {
        assert_eq!(Mount::from_degrees(45.0, 0.0, 0.0), None);
        assert_eq!(Mount::from_degrees(0.0, 89.9, 0.0), None);
        assert_eq!(Mount::from_degrees(0.0, 0.0, f64::NAN), None);
    }
}
