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

/// Tighter accelerometer bounds for stillness detection (`0.9 g` .. `1.1 g` in milli-g²).
const STILL_ACCEL_MIN_NORM_SQ: u64 = 900 * 900;
const STILL_ACCEL_MAX_NORM_SQ: u64 = 1_100 * 1_100;
/// Maximum Manhattan accelerometer delta between consecutive samples considered still (milli-g).
/// Sized above typical 3-axis MEMS rest noise so stationary boards stay locked in stillness.
const STILL_ACCEL_DELTA_MG: u32 = 120;
/// Maximum corrected per-axis gyro rate considered still (milli-deg/s, 3.5 deg/s).
const STILL_GYRO_MDPS: u32 = 3_500;
/// Upper per-axis gyro rate bound for hand-held settle when a noticeable tilt error remains
/// (milli-deg/s, 8.0 deg/s).
const SETTLE_HAND_GYRO_MDPS: u32 = 8_000;
/// Maximum Manhattan accelerometer delta during hand-held settle (milli-g).
const SETTLE_HAND_ACCEL_DELTA_MG: u32 = 240;
/// Minimum tilt error (millidegrees, 1.5°) before hand-held tremor engages fast settle.
const SETTLE_HAND_MIN_ERR_MDEG: u32 = 1_500;
/// Maximum stillness-tracked gyro bias magnitude per axis (milli-deg/s, 6.0 deg/s).
const STILL_BIAS_MAX_MDPS: i32 = 6_000;
const STILL_BIAS_MAX_Q8: i32 = STILL_BIAS_MAX_MDPS << 8;
/// Continuous stillness required before gyro bias updates and stationary yaw clamps (µs).
const STILL_BIAS_HOLD_US: u32 = 150_000;
/// Cumulative confirmed stillness duration using fast initial bias lock (µs).
const STILL_BIAS_FAST_WINDOW_US: u32 = 1_000_000;
/// Fast initial bias capture time constant (µs, 200 ms).
const STILL_BIAS_FAST_TAU_US: u32 = 200_000;
/// Steady bias tracking time constant after initial lock (µs, 1.0 s).
const STILL_BIAS_SLOW_TAU_US: u32 = 1_000_000;
/// Nominal step `alpha_q8` is defined at (µs, 100 Hz).
const NOMINAL_DT_US: u32 = 10_000;
/// Maximum `dt_us` used to scale per-step filter weights (µs, 0.5 s).
const MAX_WEIGHT_DT_US: u32 = 500_000;
/// Stillness discrete exponential rate (s⁻¹): `exp(-45 * 0.12) ≈ 0.0045`, settling 30° to < 0.5°
/// in < 120 ms across 20–400 Hz without overshoot. It applies only while recovering (see
/// `RECOVERY_ENTER_MDEG`): at rest with the tilt settled it would follow the accelerometer's noise.
const STILL_TILT_RATE_HZ: u32 = 45;
/// Tilt error (millidegrees, 1.5°) that starts a recovery: the stillness rate applies from here.
const RECOVERY_ENTER_MDEG: u32 = 1_500;
/// Tilt error (millidegrees, 0.5°) the recovery must stay under, for `RECOVERY_EXIT_HOLD_US`, to end.
const RECOVERY_EXIT_MDEG: u32 = 500;
/// Time under `RECOVERY_EXIT_MDEG` that ends a recovery (µs).
const RECOVERY_EXIT_HOLD_US: u32 = 50_000;
/// Maximum per-step gravity correction weight in Q0.8 (`218 / 256 ≈ 0.85`, zero overshoot).
const MAX_ACCEL_WEIGHT_Q8: i32 = 218;

/// Pure-integer, zero-float 6-DOF complementary attitude filter for soft-float `#![no_std]` MCUs.
///
/// Fuses milli-g accelerometer readings (`[ax, ay, az]`) and milli-degrees-per-second gyroscope
/// readings (`[gx, gy, gz]`) over variable `dt_us` microseconds into smooth, drift-corrected
/// roll, pitch, and wraparound-safe yaw in tenths of a degree.
///
/// Internally maintains millidegree (`deg * 1000`) state so high-rate IMU steps (100–400 Hz)
/// integrate cleanly without deadband truncation. Rejects gravity correction while acceleration
/// magnitude is outside `0.5 g..=1.5 g` (impact/shaking), scales gravity correction with `dt_us`,
/// converges briskly when stationary on a surface (`< 0.3 s`), and tracks stillness gyro bias to
/// eliminate stationary yaw drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComplementaryFixed {
    alpha_q8: u8,
    initialized: bool,
    roll_mdeg: i32,
    pitch_mdeg: i32,
    yaw_mdeg: i32,
    /// Learned stillness gyro zero-rate bias per axis in `mdps << 8` (1/256 mdps resolution).
    still_bias_q8: [i32; 3],
    prev_accel_mg: [i32; 3],
    /// Continuous time spent still (µs).
    still_us: u32,
    /// Cumulative confirmed-still time (µs), for fast initial bias capture.
    bias_captured_us: u32,
    /// A tilt error over `RECOVERY_ENTER_MDEG` was seen and has not yet settled.
    recovering: bool,
    /// Time the tilt error has stayed under `RECOVERY_EXIT_MDEG` during a recovery (µs).
    recovery_quiet_us: u32,
}

impl Default for ComplementaryFixed {
    fn default() -> Self {
        Self::new(DEFAULT_ALPHA_Q8)
    }
}

impl ComplementaryFixed {
    /// Creates a new filter with gyroscope weight `alpha_q8` (`0..=255`, representing
    /// `alpha_q8 / 256` at a nominal 10 ms step; accelerometer weight scales with `dt_us`).
    pub const fn new(alpha_q8: u8) -> Self {
        Self {
            alpha_q8,
            initialized: false,
            roll_mdeg: 0,
            pitch_mdeg: 0,
            yaw_mdeg: 0,
            still_bias_q8: [0; 3],
            prev_accel_mg: [0; 3],
            still_us: 0,
            bias_captured_us: 0,
            recovering: false,
            recovery_quiet_us: 0,
        }
    }

    /// Configured gyroscope weight in Q0.8 (`alpha_q8 / 256` at 10 ms).
    pub const fn alpha_q8(&self) -> u8 {
        self.alpha_q8
    }

    /// Whether the filter has been seeded by at least one sample.
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Whether the sensor is currently confirmed stationary (stillness hold satisfied).
    pub const fn is_still(&self) -> bool {
        self.still_us >= STILL_BIAS_HOLD_US
    }

    /// Current stillness-tracked gyroscope bias estimate in milli-degrees per second (`[x, y, z]`).
    pub const fn gyro_bias_mdps(&self) -> [i32; 3] {
        [
            round_div_256_i32(self.still_bias_q8[0]),
            round_div_256_i32(self.still_bias_q8[1]),
            round_div_256_i32(self.still_bias_q8[2]),
        ]
    }

    /// Resets attitude, stillness bias estimate, and clears the initialized flag so the next
    /// sample re-seeds from gravity.
    pub const fn reset(&mut self) {
        self.initialized = false;
        self.roll_mdeg = 0;
        self.pitch_mdeg = 0;
        self.yaw_mdeg = 0;
        self.still_bias_q8 = [0; 3];
        self.prev_accel_mg = [0; 3];
        self.still_us = 0;
        self.bias_captured_us = 0;
        self.recovering = false;
        self.recovery_quiet_us = 0;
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
            if let Some((roll_mdeg, pitch_mdeg)) = tilt_from_accel_mg_mdeg(accel_mg) {
                self.roll_mdeg = roll_mdeg;
                self.pitch_mdeg = pitch_mdeg;
                self.yaw_mdeg = 0;
                self.prev_accel_mg = accel_mg;
                self.still_us = 0;
                self.initialized = true;
            }
            return self.attitude();
        }
        if dt_us == 0 {
            return self.attitude();
        }

        let ax = accel_mg[0] as i64;
        let ay = accel_mg[1] as i64;
        let az = accel_mg[2] as i64;
        let norm_sq = (ax * ax) as u64 + (ay * ay) as u64 + (az * az) as u64;

        let accel_delta = abs_diff_i32(accel_mg[0], self.prev_accel_mg[0])
            .saturating_add(abs_diff_i32(accel_mg[1], self.prev_accel_mg[1]))
            .saturating_add(abs_diff_i32(accel_mg[2], self.prev_accel_mg[2]));
        self.prev_accel_mg = accel_mg;

        let bias = self.gyro_bias_mdps();
        let gx_corr = gyro_mdps[0].saturating_sub(bias[0]);
        let gy_corr = gyro_mdps[1].saturating_sub(bias[1]);
        let gz_corr = gyro_mdps[2].saturating_sub(bias[2]);

        let near_1g = norm_sq >= STILL_ACCEL_MIN_NORM_SQ && norm_sq <= STILL_ACCEL_MAX_NORM_SQ;
        let max_gyro = max_u32(
            gx_corr.unsigned_abs(),
            max_u32(gy_corr.unsigned_abs(), gz_corr.unsigned_abs()),
        );
        let gyro_quiet = max_gyro <= STILL_GYRO_MDPS;
        let still_steady = near_1g && gyro_quiet && accel_delta <= STILL_ACCEL_DELTA_MG;

        let dt_w = if dt_us > MAX_WEIGHT_DT_US {
            MAX_WEIGHT_DT_US
        } else {
            dt_us
        };

        if still_steady {
            self.still_us = self.still_us.saturating_add(dt_us);
            if self.still_us >= STILL_BIAS_HOLD_US {
                self.bias_captured_us = self.bias_captured_us.saturating_add(dt_us);
                let (tau_us, cap_q8) = if self.bias_captured_us <= STILL_BIAS_FAST_WINDOW_US {
                    (STILL_BIAS_FAST_TAU_US, 64i32)
                } else {
                    (STILL_BIAS_SLOW_TAU_US, 32i32)
                };
                // (dt_w * 256) <= 500_000 * 256 = 128_000_000 < u32::MAX: pure 32-bit division.
                let alpha_q8 = clamp_i32(((dt_w << 8) / tau_us) as i32, 1, cap_q8);
                let mut i = 0usize;
                while i < 3 {
                    // Since gyro_quiet holds, |gyro_mdps[i] - bias[i]| <= STILL_GYRO_MDPS (3_500),
                    // so |err_q8| <= 900_000 and |err_q8 * alpha_q8| <= 57_600_000 << i32::MAX.
                    let raw_q8 = clamp_i32(
                        gyro_mdps[i],
                        -STILL_BIAS_MAX_MDPS * 2,
                        STILL_BIAS_MAX_MDPS * 2,
                    ) << 8;
                    let err_q8 = raw_q8 - self.still_bias_q8[i];
                    let delta_q8 = round_div_256_i32(err_q8 * alpha_q8);
                    self.still_bias_q8[i] = clamp_i32(
                        self.still_bias_q8[i] + delta_q8,
                        -STILL_BIAS_MAX_Q8,
                        STILL_BIAS_MAX_Q8,
                    );
                    i += 1;
                }
            }
        } else {
            self.still_us = 0;
        }

        let (roll_pred, pitch_pred) = if self.still_us >= STILL_BIAS_HOLD_US {
            // Confirmed stationary on a surface: clamp gyro integration to zero so yaw does not
            // drift while gravity correction finishes converging roll and pitch.
            (self.roll_mdeg, self.pitch_mdeg)
        } else {
            let bias = self.gyro_bias_mdps();
            let gx = gyro_mdps[0].saturating_sub(bias[0]);
            let gy = gyro_mdps[1].saturating_sub(bias[1]);
            let gz = gyro_mdps[2].saturating_sub(bias[2]);
            let dt = dt_us as i64;
            let d_roll = round_div_1_000_000_i64(gx as i64 * dt);
            let d_pitch = round_div_1_000_000_i64(gy as i64 * dt);
            let d_yaw = round_div_1_000_000_i64(gz as i64 * dt);

            self.yaw_mdeg = wrap_mdeg_180(self.yaw_mdeg.saturating_add(d_yaw));
            (
                wrap_mdeg_180(self.roll_mdeg.saturating_add(d_roll)),
                clamp_i32(self.pitch_mdeg.saturating_add(d_pitch), -90_000, 90_000),
            )
        };

        // Apply dt-scaled gravity correction when total acceleration is near 1 g (0.5 g..=1.5 g),
        // with crisp discrete-exponential convergence when stationary or held nearly still.
        if norm_sq >= ACCEL_MIN_NORM_SQ && norm_sq <= ACCEL_MAX_NORM_SQ {
            if let Some((acc_roll, acc_pitch)) = tilt_from_accel_mg_mdeg(accel_mg) {
                let err_roll = wrap_mdeg_180(acc_roll - roll_pred);
                let err_pitch = acc_pitch - pitch_pred;
                let max_err = max_u32(err_roll.unsigned_abs(), err_pitch.unsigned_abs());

                let nominal_w = 256u32 - self.alpha_q8 as u32;
                let base_w = if nominal_w == 0 {
                    0
                } else {
                    clamp_i32(
                        ((nominal_w * dt_w + (NOMINAL_DT_US / 2)) / NOMINAL_DT_US) as i32,
                        1,
                        MAX_ACCEL_WEIGHT_Q8,
                    )
                };
                if max_err > RECOVERY_ENTER_MDEG {
                    self.recovering = true;
                    self.recovery_quiet_us = 0;
                } else if self.recovering {
                    if max_err < RECOVERY_EXIT_MDEG {
                        self.recovery_quiet_us = self.recovery_quiet_us.saturating_add(dt_us);
                        if self.recovery_quiet_us >= RECOVERY_EXIT_HOLD_US {
                            self.recovering = false;
                        }
                    } else {
                        self.recovery_quiet_us = 0;
                    }
                }
                let accel_w = if nominal_w > 0 && near_1g && self.recovering {
                    let rate_hz = if gyro_quiet {
                        STILL_TILT_RATE_HZ
                    } else if max_gyro < SETTLE_HAND_GYRO_MDPS
                        && accel_delta <= SETTLE_HAND_ACCEL_DELTA_MG
                        && max_err > SETTLE_HAND_MIN_ERR_MDEG
                    {
                        (STILL_TILT_RATE_HZ * (SETTLE_HAND_GYRO_MDPS - max_gyro))
                            / (SETTLE_HAND_GYRO_MDPS - STILL_GYRO_MDPS)
                    } else {
                        0
                    };
                    if rate_hz > 0 {
                        let still_w = exp_settle_weight_q8(rate_hz, dt_w);
                        if still_w > base_w { still_w } else { base_w }
                    } else {
                        base_w
                    }
                } else {
                    base_w
                };

                let corr_roll = round_div_256_i32(err_roll * accel_w);
                self.roll_mdeg = wrap_mdeg_180(roll_pred + corr_roll);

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

const fn max_u32(a: u32, b: u32) -> u32 {
    if a > b { a } else { b }
}

/// Pure 32-bit integer approximation of `round(256 * (1 - exp(-rate_hz * dt_us * 1e-6)))`,
/// clamped to `[1, MAX_ACCEL_WEIGHT_Q8]`. Emits zero float and zero 64-bit division codegen.
const fn exp_settle_weight_q8(rate_hz: u32, dt_us: u32) -> i32 {
    // x_q8 = rate_hz * dt_us * 256 / 1_000_000 ≈ (rate_hz * dt_us) / 3_906.
    // rate_hz <= 45 and dt_us <= 500_000 => product <= 22_500_000 << u32::MAX.
    let mut x_q8 = (rate_hz * dt_us) / 3_906;
    if x_q8 > 1_024 {
        x_q8 = 1_024;
    }
    // 3rd-order denominator for exp(x) ≈ 1 + x + x^2/2 + x^3/6 in Q8:
    // x_q8 <= 1024 => x_sq <= 1_048_576 and x_cu_q8 <= 4_194_304 << u32::MAX.
    let x_sq = x_q8 * x_q8;
    let denom_q8 = 256 + x_q8 + (x_sq >> 9) + (((x_sq >> 8) * x_q8) / 1_536);
    let remain_q8 = 65_536 / denom_q8;
    let weight = 256i32 - remain_q8 as i32;
    clamp_i32(weight, 1, MAX_ACCEL_WEIGHT_Q8)
}

const fn abs_diff_i32(a: i32, b: i32) -> u32 {
    (a as i64 - b as i64).unsigned_abs() as u32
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

/// Pure-integer four-quadrant `atan2(y, x)` in millidegrees (`-180_000..=180_000`) using
/// 15-iteration integer CORDIC.
const fn atan2_mdeg(y: i32, x: i32) -> i32 {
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

    angle_mdeg
}

/// Pure-integer four-quadrant `atan2(y, x)` in tenths of a degree (`-1800..=1800`), accurate to
/// within `0.1°` across the full `[-180°, +180°]` circle using 15-iteration integer CORDIC.
///
/// Returns `0` when `x == 0 && y == 0`. Uses `i64` intermediates so `i32::MIN` never overflows.
pub const fn atan2_deg_x10(y: i32, x: i32) -> i16 {
    mdeg_to_deg_x10(atan2_mdeg(y, x))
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

/// Computes static gravity `(roll_mdeg, pitch_mdeg)` in millidegrees from `[ax, ay, az]`.
const fn tilt_from_accel_mg_mdeg(accel_mg: [i32; 3]) -> Option<(i32, i32)> {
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
    Some((
        atan2_mdeg(accel_mg[1], accel_mg[2]),
        atan2_mdeg(neg_ax, yz_i32),
    ))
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
    match tilt_from_accel_mg_mdeg(accel_mg) {
        Some((roll_mdeg, pitch_mdeg)) => Some(TiltFixed {
            roll_deg_x10: mdeg_to_deg_x10(roll_mdeg),
            pitch_deg_x10: mdeg_to_deg_x10(pitch_mdeg),
        }),
        None => None,
    }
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

    #[test]
    fn placing_on_table_after_dynamic_tilt_error_settles_within_150ms_at_any_rate() {
        for dt_us in [10_000u32, 20_000u32, 33_333u32, 50_000u32] {
            let mut f = ComplementaryFixed::default();
            f.update([0, 0, 1000], [0, 0, 0], dt_us);

            // 0.4 s of high-g shake (2 g -> gravity ignored) with 65 deg/s roll -> ~26 deg error.
            let shake_steps = (400_000 / dt_us).max(1);
            for _ in 0..shake_steps {
                f.update([0, 0, 2000], [65_000, -40_000, 0], dt_us);
            }
            let landing = f.attitude();
            assert!(
                landing.roll_deg_x10 > 200,
                "dt={dt_us}: expected >20 deg error at landing, got {}",
                landing.roll_deg_x10
            );

            // Place flat and still on the table for <= 150 ms: must settle to <= 0.5 deg without overshoot.
            let mut elapsed = 0u32;
            let mut min_roll = landing.roll_deg_x10;
            while elapsed < 150_000 {
                let step = dt_us.min(150_000 - elapsed);
                let a = f.update([0, 0, 1000], [0, 0, 0], step);
                elapsed += step;
                if a.roll_deg_x10 < min_roll {
                    min_roll = a.roll_deg_x10;
                }
            }
            let settled = f.attitude();
            assert!(
                settled.roll_deg_x10.abs() <= 5,
                "dt={dt_us}: roll still {} deg_x10 after {elapsed} us on table",
                settled.roll_deg_x10
            );
            assert!(
                settled.pitch_deg_x10.abs() <= 5,
                "dt={dt_us}: pitch still {} deg_x10 after {elapsed} us on table",
                settled.pitch_deg_x10
            );
            assert!(
                min_roll >= 0,
                "dt={dt_us}: roll overshot to {min_roll} deg_x10"
            );
        }
    }

    #[test]
    fn stillness_gyro_bias_cancels_stationary_drift_and_preserves_turns() {
        let bias = [1_200i32, -900, 1_800]; // 1.2, -0.9, 1.8 deg/s
        let dt_us = 20_000u32; // 50 Hz
        let mut f = ComplementaryFixed::default();
        f.update([0, 0, 1000], bias, dt_us);

        // Sit still for 1 s so bias locks and yaw clamps.
        for _ in 0..50 {
            f.update([0, 0, 1000], bias, dt_us);
        }
        assert!(f.is_still());
        let learned = f.gyro_bias_mdps();
        for axis in 0..3 {
            assert!(
                (learned[axis] - bias[axis]).abs() <= 150,
                "axis {axis} bias after 1 s: {} vs {}",
                learned[axis],
                bias[axis]
            );
        }
        let yaw_1s = f.attitude().yaw_deg_x10;

        // Sit still for 10 more seconds: yaw must not drift at all (vs +18 deg without bias/clamp).
        for _ in 0..500 {
            f.update([0, 0, 1000], bias, dt_us);
        }
        let drift = (i32::from(f.attitude().yaw_deg_x10) - i32::from(yaw_1s)).abs();
        assert_eq!(
            drift, 0,
            "stationary yaw drifted by {drift} deg_x10 over 10 s"
        );

        // Turn 90 deg at 90 deg/s for 1 s: bias must stay frozen and turn must be accurate.
        let yaw_before = f.attitude().yaw_deg_x10;
        let turn = [bias[0], bias[1], bias[2] + 90_000];
        for _ in 0..50 {
            f.update([0, 0, 1000], turn, dt_us);
        }
        let mut delta = i32::from(f.attitude().yaw_deg_x10) - i32::from(yaw_before);
        if delta > 1800 {
            delta -= 3600;
        } else if delta < -1800 {
            delta += 3600;
        }
        assert!(
            (delta - 900).abs() <= 20,
            "90 deg turn produced {delta} deg_x10 (expected ~900)"
        );
    }
}
