//! Stationary jitter and motion tracking, with sensor noise. Run with `--nocapture` to see the
//! numbers each case prints.
//!
//! The noise is Gaussian-like (the sum of twelve uniforms). Accelerometer 0.022 m/s² and
//! gyroscope 0.0017 rad/s per axis, at 100 Hz: with the still-tilt rate applied at rest, this
//! gives about the ±0.18° roll and pitch swing seen on the reference board at rest.

// Each case prints its numbers as the evidence for the change; `--nocapture` shows them.
#![allow(clippy::print_stdout)]

use super::*;
use crate::fusion::math::abs;
use crate::fusion::testutil::{Rng, sensor_accel, sensor_field};

const G: f32 = STANDARD_GRAVITY;
const FIELD: Vec3 = [20.0, 0.0, -40.0];
const ACCEL_SIGMA: f32 = 0.022;
const GYRO_SIGMA: f32 = 0.0017;
const MAG_SIGMA_UT: f32 = 0.3;
const STEP_US: u64 = 10_000;

fn deg(r: f32) -> f32 {
    r * 180.0 / core::f32::consts::PI
}

/// About N(0, 1): the sum of twelve uniforms on [0, 1), less 6.
fn gauss(rng: &mut Rng) -> f32 {
    let mut s = 0.0;
    for _ in 0..12 {
        s += rng.unit();
    }
    s - 6.0
}

fn noisy(rng: &mut Rng, v: Vec3, sigma: f32) -> Vec3 {
    [
        v[0] + sigma * gauss(rng),
        v[1] + sigma * gauss(rng),
        v[2] + sigma * gauss(rng),
    ]
}

/// The reference board's configuration: Mahony, still-tracked gyroscope bias, kp 1, ki 0.05.
fn board_config(algorithm: Algorithm, mode: Mode) -> OrientationConfig {
    OrientationConfig {
        algorithm,
        mode,
        kp: 1.0,
        ki: 0.05,
        beta: 0.1,
        auto_gyro_bias: true,
        ..OrientationConfig::default()
    }
}

#[derive(Default)]
struct Spread {
    min: [f32; 3],
    max: [f32; 3],
    sum: [f64; 3],
    sum_sq: [f64; 3],
    n: u32,
}

impl Spread {
    fn add(&mut self, v: [f32; 3]) {
        for i in 0..3 {
            if self.n == 0 || v[i] < self.min[i] {
                self.min[i] = v[i];
            }
            if self.n == 0 || v[i] > self.max[i] {
                self.max[i] = v[i];
            }
            self.sum[i] += f64::from(v[i]);
            self.sum_sq[i] += f64::from(v[i]) * f64::from(v[i]);
        }
        self.n += 1;
    }

    fn p2p(&self, i: usize) -> f32 {
        self.max[i] - self.min[i]
    }

    fn std(&self, i: usize) -> f32 {
        let n = f64::from(self.n);
        let mean = self.sum[i] / n;
        let var = (self.sum_sq[i] / n - mean * mean).max(0.0);
        math::sqrt(var as f32)
    }
}

/// Holds the board still at roll 3°, pitch -6.75° with noise for 3 s to settle, then measures the
/// roll, pitch and yaw spread (degrees) over the next 30 s.
fn stationary(algorithm: Algorithm, mode: Mode, seed: u32) -> Spread {
    let mut rng = Rng::new(seed);
    let truth = Quat::from_euler_deg(3.0, -6.75, 0.0);
    let accel = sensor_accel(truth, G);
    let field = sensor_field(truth, FIELD);
    let bias = [0.004, -0.003, 0.002];
    let mut o = Orientation::new(board_config(algorithm, mode));
    let mut spread = Spread::default();
    for k in 0..3_300u64 {
        let t = k * STEP_US;
        let gyro = noisy(&mut rng, bias, GYRO_SIGMA);
        let a = noisy(&mut rng, accel, ACCEL_SIGMA);
        if mode == Mode::NineAxis {
            let m = noisy(&mut rng, field, MAG_SIGMA_UT);
            o.update_mag_with_imu(t, m, true, gyro, a);
        }
        o.update_imu(t, gyro, a);
        if k >= 300 {
            let out = o.output();
            spread.add([deg(out.roll), deg(out.pitch), deg(out.yaw)]);
        }
    }
    spread
}

/// Rocks the board ±20° in roll and ±10° in pitch at 0.5 Hz for 10 s with noise, then puts it
/// down level. Returns the RMS and largest tilt error during the motion (degrees), and the time
/// after it stops until roll and pitch stay within 0.5° (ms).
fn rocking(algorithm: Algorithm, seed: u32) -> (f32, f32, u64) {
    let mut rng = Rng::new(seed);
    let mut o = Orientation::new(board_config(algorithm, Mode::SixAxis));
    let w = 2.0 * core::f32::consts::PI * 0.5;
    let (r_amp, p_amp) = (20.0_f32.to_radians(), 10.0_f32.to_radians());
    let mut sum_sq = 0.0_f64;
    let mut worst = 0.0_f32;
    let mut n = 0u32;
    let mut t_us = 0u64;
    let steps = 1_000u64;
    for k in 0..=steps {
        t_us = k * STEP_US;
        let t = t_us as f32 * 1e-6;
        let (s, c) = math::sin_cos(w * t);
        let (roll, pitch) = (r_amp * s, p_amp * s);
        let (roll_rate, pitch_rate) = (r_amp * w * c, p_amp * w * c);
        let truth = Quat::from_euler_rad(roll, pitch, 0.0);
        let gyro = crate::fusion::testutil::body_rates(roll, roll_rate, pitch_rate);
        o.update_imu(
            t_us,
            noisy(&mut rng, gyro, GYRO_SIGMA),
            noisy(&mut rng, sensor_accel(truth, G), ACCEL_SIGMA),
        );
        if k >= 200 {
            let out = o.output();
            let e = abs(deg(out.roll - roll)).max(abs(deg(out.pitch - pitch)));
            sum_sq += f64::from(e) * f64::from(e);
            worst = worst.max(e);
            n += 1;
        }
    }
    // Stop where the motion ended and keep still, with noise, for 2 s.
    let t_stop = t_us;
    let (s, _) = math::sin_cos(w * t_us as f32 * 1e-6);
    let rest = Quat::from_euler_rad(r_amp * s, p_amp * s, 0.0);
    let (rr, rp, _) = rest.euler();
    let mut last_out = t_stop;
    for k in 1..=200u64 {
        t_us = t_stop + k * STEP_US;
        o.update_imu(
            t_us,
            noisy(&mut rng, [0.0; 3], GYRO_SIGMA),
            noisy(&mut rng, sensor_accel(rest, G), ACCEL_SIGMA),
        );
        let out = o.output();
        if abs(deg(out.roll - rr)) > 0.5 || abs(deg(out.pitch - rp)) > 0.5 {
            last_out = t_us;
        }
    }
    let rms = math::sqrt((sum_sq / f64::from(n)) as f32);
    (rms, worst, (last_out - t_stop) / 1_000)
}

/// Shakes the board for 0.4 s under 2 g with the gyroscope drifting (about 25° of tilt error),
/// then sets it down level with noise. Returns the time until roll and pitch stay within 0.5° (ms).
fn shake_then_set_down(algorithm: Algorithm, seed: u32) -> u64 {
    let mut rng = Rng::new(seed);
    let mut o = Orientation::new(board_config(algorithm, Mode::SixAxis));
    let level = [0.0, 0.0, G];
    let mut t_us = 0u64;
    for _ in 0..200 {
        o.update_imu(
            t_us,
            noisy(&mut rng, [0.0; 3], GYRO_SIGMA),
            noisy(&mut rng, level, ACCEL_SIGMA),
        );
        t_us += STEP_US;
    }
    for _ in 0..40 {
        o.update_imu(t_us, [1.1, -0.7, 0.0], [0.0, 0.0, 2.0 * G]);
        t_us += STEP_US;
    }
    assert!(deg(abs(o.output().roll)) > 20.0);
    let t_stop = t_us;
    let mut last_out = t_stop;
    for _ in 0..200 {
        o.update_imu(
            t_us,
            noisy(&mut rng, [0.0; 3], GYRO_SIGMA),
            noisy(&mut rng, level, ACCEL_SIGMA),
        );
        let out = o.output();
        if deg(abs(out.roll)) > 0.5 || deg(abs(out.pitch)) > 0.5 {
            last_out = t_us;
        }
        t_us += STEP_US;
    }
    (last_out - t_stop) / 1_000
}

#[test]
fn at_rest_the_tilt_does_not_follow_accelerometer_noise() {
    let mut spreads = std::vec::Vec::new();
    for (algorithm, mode) in [
        (Algorithm::Mahony, Mode::SixAxis),
        (Algorithm::Mahony, Mode::NineAxis),
        (Algorithm::Madgwick, Mode::SixAxis),
    ] {
        let s = stationary(algorithm, mode, 0x5eed);
        std::println!(
            "{algorithm:?} {mode:?} at rest, 30 s: p2p roll {:.4} pitch {:.4} yaw {:.4} deg, \
             std roll {:.4} pitch {:.4} yaw {:.4} deg",
            s.p2p(0),
            s.p2p(1),
            s.p2p(2),
            s.std(0),
            s.std(1),
            s.std(2),
        );
        spreads.push((algorithm, mode, s));
    }
    // Madgwick's step is a normalized gradient of fixed size (`beta`), so at rest it moves by
    // that much toward each noisy sample whatever the error: its spread is printed, not held here.
    for (algorithm, mode, s) in spreads {
        if algorithm == Algorithm::Madgwick {
            continue;
        }
        assert!(
            s.p2p(0) < 0.1 && s.p2p(1) < 0.1,
            "{algorithm:?} {mode:?}: roll {} pitch {} deg peak to peak at rest",
            s.p2p(0),
            s.p2p(1)
        );
    }
}

#[test]
fn motion_is_tracked_and_the_tilt_settles_when_set_down() {
    for algorithm in [Algorithm::Mahony, Algorithm::Madgwick] {
        let (rms, worst, _) = rocking(algorithm, 0xface);
        let settle_ms = shake_then_set_down(algorithm, 0xbeef);
        std::println!(
            "{algorithm:?} rocking ±20°/±10° at 0.5 Hz: tilt error RMS {rms:.3} max {worst:.3} deg; \
             after a 25° shake error, within 0.5° {settle_ms} ms after set-down"
        );
        assert!(worst < 3.0, "{algorithm:?}: worst tilt error {worst} deg");
        assert!(settle_ms <= 150, "{algorithm:?}: {settle_ms} ms to settle");
    }
}

/// The integer filter at rest at roll 3°, pitch -6.75°, with the same noise in its own units (mg,
/// mdeg/s), at 100 Hz: the roll and pitch spread over 30 s, in tenths of a degree, after 3 s.
fn fixed_stationary(seed: u32) -> (i32, i32) {
    use crate::fusion::ComplementaryFixed;
    let mut rng = Rng::new(seed);
    let truth = Quat::from_euler_deg(3.0, -6.75, 0.0);
    let a = sensor_accel(truth, 1_000.0);
    let accel_sigma_mg = ACCEL_SIGMA / G * 1_000.0;
    let gyro_sigma_mdps = deg(GYRO_SIGMA) * 1_000.0;
    let mut f = ComplementaryFixed::default();
    let (mut lo, mut hi) = ([i32::MAX; 2], [i32::MIN; 2]);
    for k in 0..3_300u32 {
        let am = noisy(&mut rng, a, accel_sigma_mg);
        let gm = noisy(&mut rng, [0.0; 3], gyro_sigma_mdps);
        let att = f.update(
            [am[0] as i32, am[1] as i32, am[2] as i32],
            [gm[0] as i32, gm[1] as i32, gm[2] as i32],
            STEP_US as u32,
        );
        if k >= 300 {
            let v = [i32::from(att.roll_deg_x10), i32::from(att.pitch_deg_x10)];
            for i in 0..2 {
                lo[i] = lo[i].min(v[i]);
                hi[i] = hi[i].max(v[i]);
            }
        }
    }
    (hi[0] - lo[0], hi[1] - lo[1])
}

#[test]
fn the_integer_filter_at_rest_does_not_follow_accelerometer_noise() {
    let (roll, pitch) = fixed_stationary(0x5eed);
    std::println!(
        "ComplementaryFixed at rest, 30 s: p2p roll {} pitch {} tenths of a degree",
        roll,
        pitch
    );
    assert!(
        roll <= 1 && pitch <= 1,
        "roll {roll} pitch {pitch} tenths peak to peak"
    );
}
