#![allow(clippy::needless_range_loop)]

use super::*;
use crate::fusion::math::{self, abs, sin_cos};
use crate::fusion::testutil::{Rng, body_rates, sensor_accel, sensor_field};

/// Field in µT, world frame: north is +x, dipping down (dip about 63 degrees).
const FIELD: Vec3 = [20.0, 0.0, -40.0];
const G: f32 = STANDARD_GRAVITY;

fn deg(r: f32) -> f32 {
    r * 180.0 / core::f32::consts::PI
}

fn nine_axis(kp: f32, ki: f32) -> OrientationConfig {
    OrientationConfig {
        mode: Mode::NineAxis,
        kp,
        ki,
        ..OrientationConfig::default()
    }
}

/// Roll and pitch truth: sinusoids. Returns `(roll, pitch, roll_rate, pitch_rate)`.
fn sinusoid_truth(t: f32) -> (f32, f32, f32, f32) {
    let (sr, cr) = sin_cos(0.3 * t);
    let (sp, cp) = sin_cos(0.4 * t + 1.0);
    (0.3 * sr, 0.2 * sp, 0.3 * 0.3 * cr, 0.2 * 0.4 * cp)
}

#[test]
fn static_tilt_converges_within_half_a_degree() {
    // The first sample sets the attitude (from gravity), so a board that
    // starts tilted holds it. A step from level is slow with the integral
    // gain (ki 0.05 settles over tens of seconds); see the doc.
    let mut o = Orientation::new(OrientationConfig::default());
    let a = sensor_accel(Quat::from_euler_deg(20.0, -10.0, 0.0), G);
    o.update_imu(0, [0.0; 3], a);
    for k in 1..=500u64 {
        o.update_imu(k * 10_000, [0.0; 3], a);
    }
    let out = o.output();
    assert!(out.valid);
    assert!((deg(out.roll) - 20.0).abs() < 0.5, "roll {}", deg(out.roll));
    assert!(
        (deg(out.pitch) + 10.0).abs() < 0.5,
        "pitch {}",
        deg(out.pitch)
    );
    for i in 0..3 {
        assert!((out.gravity[i] - a[i]).abs() < 0.05, "gravity {i}");
        assert!(abs(out.linear_acceleration[i]) < 0.05);
    }
}

#[test]
fn madgwick_converges_from_a_wrong_start() {
    let cfg = OrientationConfig {
        algorithm: Algorithm::Madgwick,
        beta: 0.3,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);
    o.update_imu(0, [0.0; 3], [0.0, 0.0, G]);
    let a = sensor_accel(Quat::from_euler_deg(20.0, -10.0, 0.0), G);
    for k in 1..=2000u64 {
        o.update_imu(k * 10_000, [0.0; 3], a);
    }
    let out = o.output();
    assert!((deg(out.roll) - 20.0).abs() < 0.5, "roll {}", deg(out.roll));
    assert!(
        (deg(out.pitch) + 10.0).abs() < 0.5,
        "pitch {}",
        deg(out.pitch)
    );
    assert_eq!(out.gyro_bias, [0.0; 3]);
}

#[test]
fn gyro_bias_is_estimated_and_tilt_holds() {
    let bias = [0.02_f32, 0.02, 0.02];
    // Mahony gains kp 2, ki 0.2: the integral term's slow pole is about 9 s.
    // The default ki of 0.01 would take about 100 s (see the report).
    for cfg in [
        nine_axis(2.0, 0.2),
        OrientationConfig {
            kp: 2.0,
            ki: 0.2,
            ..OrientationConfig::default()
        },
    ] {
        let nine = cfg.mode == Mode::NineAxis;
        let mut o = Orientation::new(cfg);
        let mut worst = 0.0_f32;
        for k in 0..=6000u64 {
            let t_us = k * 10_000;
            let t = t_us as f32 * 1e-6;
            let (roll, pitch, rr, pr) = sinusoid_truth(t);
            let q = Quat::from_euler_rad(roll, pitch, 0.0);
            let gyro = math::add(body_rates(roll, rr, pr), bias);
            if nine {
                o.update_mag(t_us, sensor_field(q, FIELD), true);
            }
            o.update_imu(t_us, gyro, sensor_accel(q, G));
            if t > 0.5 {
                let out = o.output();
                let e = math::norm([deg(out.roll - roll), deg(out.pitch - pitch), 0.0]);
                worst = math::max(worst, e);
            }
        }
        let out = o.output();
        assert!(
            (out.gyro_bias[0] - bias[0]).abs() < 0.005,
            "bx {}",
            out.gyro_bias[0]
        );
        assert!(
            (out.gyro_bias[1] - bias[1]).abs() < 0.005,
            "by {}",
            out.gyro_bias[1]
        );
        assert!(
            worst < 1.0,
            "roll/pitch error {worst} deg (nine-axis: {nine})"
        );
    }
}

#[test]
fn six_axis_yaw_is_relative_and_drifts_with_z_bias() {
    let mut o = Orientation::new(OrientationConfig::default());
    for k in 0..=6000u64 {
        o.update_imu(k * 10_000, [0.0, 0.0, 0.01], [0.0, 0.0, G]);
    }
    // Gravity cannot observe z: yaw grows as bias * t = 0.6 rad.
    let yaw = o.output().yaw;
    assert!((yaw - 0.6).abs() < 0.05, "yaw {yaw}");
}

#[test]
fn nine_axis_yaw_holds_against_z_bias() {
    let mut o = Orientation::new(nine_axis(2.0, 0.2));
    for k in 0..=6000u64 {
        let t_us = k * 10_000;
        if k % 10 == 0 {
            o.update_mag(t_us, FIELD, true);
        }
        o.update_imu(t_us, [0.0, 0.0, 0.01], [0.0, 0.0, G]);
    }
    let out = o.output();
    assert!(deg(out.yaw).abs() < 2.0, "yaw {} deg", deg(out.yaw));
    assert!(!out.magnetic_disturbance);
}

#[test]
fn magnetic_disturbance_is_rejected_and_yaw_does_not_jump() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    let a = [0.0, 0.0, G];
    for k in 0..=1000u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, FIELD, true);
        o.update_imu(t_us, [0.0; 3], a);
    }
    assert!(!o.output().magnetic_disturbance);
    let yaw_before = o.output().yaw;

    // Field magnitude 30 % off: disturbed for the next 5 s.
    let disturbed = math::scale(FIELD, 1.3);
    let mut yaw_min = f32::MAX;
    let mut yaw_max = f32::MIN;
    for k in 1001..=1500u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, disturbed, true);
        o.update_imu(t_us, [0.0; 3], a);
        let out = o.output();
        assert!(out.magnetic_disturbance, "flag at sample {k}");
        yaw_min = math::min(yaw_min, out.yaw);
        yaw_max = math::max(yaw_max, out.yaw);
    }
    assert!(
        deg(yaw_max - yaw_min) < 1.0,
        "yaw moved {} deg",
        deg(yaw_max - yaw_min)
    );
    assert!(abs(o.output().yaw - yaw_before) < 0.0175);

    // Back to normal: the magnetometer is used again.
    for k in 1501..=1600u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, FIELD, true);
        o.update_imu(t_us, [0.0; 3], a);
    }
    assert!(!o.output().magnetic_disturbance);
}

#[test]
fn untrusted_magnetometer_is_flagged_and_unused() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    for k in 0..=200u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, FIELD, false);
        o.update_imu(t_us, [0.0; 3], [0.0, 0.0, G]);
    }
    assert!(o.output().magnetic_disturbance);
}

#[test]
fn stale_magnetometer_counts_as_absent() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    o.update_mag(0, FIELD, true);
    o.update_imu(0, [0.0; 3], [0.0, 0.0, G]);
    o.update_imu(400_000, [0.0; 3], [0.0, 0.0, G]);
    assert!(!o.output().magnetic_disturbance, "fresh at 0.4 s");
    o.update_imu(600_000, [0.0; 3], [0.0, 0.0, G]);
    assert!(o.output().magnetic_disturbance, "absent at 0.6 s");
}

#[test]
fn variable_dt_gives_the_same_attitude() {
    let run = |jitter: bool| -> (f32, f32) {
        let mut o = Orientation::new(OrientationConfig::default());
        let mut rng = Rng::new(99);
        let mut t_us = 0u64;
        let end_us = 5_000_000u64;
        loop {
            let t = t_us as f32 * 1e-6;
            let (roll, pitch, rr, pr) = sinusoid_truth(t);
            let q = Quat::from_euler_rad(roll, pitch, 0.0);
            o.update_imu(t_us, body_rates(roll, rr, pr), sensor_accel(q, G));
            if t_us >= end_us {
                break;
            }
            let step = if jitter {
                // 0.5 to 1.5 times the nominal 10 ms.
                (10_000.0 * (0.5 + rng.unit())) as u64
            } else {
                10_000
            };
            t_us = (t_us + step).min(end_us);
        }
        let out = o.output();
        (out.roll, out.pitch)
    };
    let (r0, p0) = run(false);
    let (r1, p1) = run(true);
    assert!(deg(abs(r0 - r1)) < 0.5, "roll {} vs {}", deg(r0), deg(r1));
    assert!(deg(abs(p0 - p1)) < 0.5, "pitch {} vs {}", deg(p0), deg(p1));
}

#[test]
fn gap_is_reanchored_not_integrated() {
    let mut o = Orientation::new(OrientationConfig::default());
    let a = [0.0, 0.0, G];
    o.update_imu(0, [0.0; 3], a);
    // A two second gap with a large rate: the attitude must not move.
    o.update_imu(2_000_000, [0.0, 0.0, 1.0], a);
    assert!(
        abs(o.output().yaw) < 1e-6,
        "gap integrated: {}",
        o.output().yaw
    );
    // The next close sample integrates normally.
    o.update_imu(2_010_000, [0.0, 0.0, 1.0], a);
    assert!(
        (o.output().yaw - 0.01).abs() < 1e-3,
        "yaw {}",
        o.output().yaw
    );
}

#[test]
fn mount_rotation_maps_sensor_to_body() {
    // Sensor mounted yawed 90 degrees: body = mount * sensor.
    let mount = Quat::from_euler_deg(0.0, 0.0, 90.0);
    let cfg = OrientationConfig {
        mount,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);
    let q_ws = Quat::from_euler_deg(15.0, 0.0, 0.0);
    let a = sensor_accel(q_ws, G);
    o.update_imu(0, [0.0; 3], a);
    let out = o.output();
    // quaternion = q_world_sensor * mount^-1.
    let expected = q_ws.mul(mount.conj());
    let dot = out.quaternion.w * expected.w
        + out.quaternion.x * expected.x
        + out.quaternion.y * expected.y
        + out.quaternion.z * expected.z;
    assert!(abs(dot) > 0.9999, "quaternion mismatch {dot}");
    // Gravity is a body-frame vector.
    let body_a = mount.rotate(a);
    for i in 0..3 {
        assert!((out.gravity[i] - body_a[i]).abs() < 1e-3);
    }
}

#[test]
fn outputs_stay_finite_over_random_input() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    let mut rng = Rng::new(1234);
    let mut t_us = 0u64;
    for _ in 0..20_000 {
        t_us += 5_000 + (rng.unit() * 10_000.0) as u64;
        let g = [rng.signed(), rng.signed(), rng.signed()];
        let a = [
            rng.signed() * 20.0,
            rng.signed() * 20.0,
            G + rng.signed() * 5.0,
        ];
        let field = math::scale(FIELD, 1.0 + 0.5 * rng.signed());
        o.update_mag(t_us, field, rng.unit() < 0.8);
        o.update_imu(t_us, g, a);
        let out = o.output();
        assert!(out.roll.is_finite() && out.pitch.is_finite() && out.yaw.is_finite());
        assert!(out.quaternion.w.is_finite());
        assert!(abs(out.yaw) <= core::f32::consts::PI + 1e-3);
    }
}

#[test]
fn board_measured_static_values_hold_the_attitude() {
    // The example board, at rest on the bench: accelerometer (9.793, -0.099, -0.440)
    // m/s², gyroscope about (0, -0.005, 0.002) rad/s, 100 Hz, 6-axis.
    let mut o = Orientation::new(OrientationConfig::default());
    let a = [9.793, -0.099, -0.440];
    let g = [0.0, -0.005, 0.002];
    for k in 0..500u64 {
        o.update_imu(k * 10_000, g, a);
    }
    let out = o.output();
    // The board is on its side (gravity along the sensor's X): the attitude
    // must follow the accelerometer, not a level start.
    assert!(
        (deg(out.pitch) + 87.0).abs() < 2.0,
        "pitch {} deg",
        deg(out.pitch)
    );
    for i in 0..3 {
        assert!(
            (out.gravity[i] - a[i]).abs() < 0.1,
            "gravity {i}: {:?}",
            out.gravity
        );
    }
}

#[test]
fn an_unusable_first_sample_does_not_fix_the_start_level() {
    // A zero accelerometer reading (no data yet) must not start the filter:
    // the first usable sample sets the attitude from gravity.
    let mut o = Orientation::new(OrientationConfig::default());
    o.update_imu(0, [0.0; 3], [0.0; 3]);
    let a = [9.793, -0.099, -0.440];
    o.update_imu(10_000, [0.0; 3], a);
    let out = o.output();
    assert!(
        (deg(out.pitch) + 87.4).abs() < 2.0,
        "first pitch {} deg",
        deg(out.pitch)
    );
}

#[test]
fn disturbed_magnetometer_degrades_to_six_axis() {
    // A still board with an untrusted magnetometer (its raw field is far from
    // Earth's): the nine-axis filter ignores the field and must match the
    // six-axis filter's roll and pitch, with the disturbance flagged.
    let a = sensor_accel(Quat::from_euler_deg(15.0, -8.0, 0.0), G);
    let field = [-37.0, 140.0, -75.0];
    let mut six = Orientation::new(OrientationConfig::default());
    let mut nine = Orientation::new(nine_axis(1.0, 0.05));
    for k in 0..6000u64 {
        let t = k * 10_000;
        six.update_imu(t, [0.0; 3], a);
        nine.update_imu(t, [0.0; 3], a);
        if k % 10 == 0 {
            nine.update_mag(t, field, false);
        }
    }
    let (s, n) = (six.output(), nine.output());
    assert!(n.magnetic_disturbance);
    assert!(!s.magnetic_disturbance);
    assert!(
        abs(s.roll - n.roll) < 1e-4 && abs(s.pitch - n.pitch) < 1e-4,
        "six {:?} nine {:?}",
        (deg(s.roll), deg(s.pitch)),
        (deg(n.roll), deg(n.pitch))
    );
    assert!((deg(n.roll) - 15.0).abs() < 0.5, "roll {}", deg(n.roll));
    assert!((deg(n.pitch) + 8.0).abs() < 0.5, "pitch {}", deg(n.pitch));
}

/// The field `FIELD` scaled to a total of `ut` µT: the same direction, so only the magnitude differs.
fn field_of(ut: f32) -> Vec3 {
    math::scale(FIELD, ut / math::norm(FIELD))
}

/// Whether one magnetometer sample of total `ut` µT, on a fresh nine-axis filter, is ignored.
fn ignored_at(ut: f32) -> bool {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    o.update_mag(0, field_of(ut), true);
    o.output().magnetic_disturbance
}

#[test]
fn a_field_of_50_microtesla_is_used() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    o.update_mag(0, field_of(50.0), true);
    o.update_imu(0, [0.0; 3], [0.0, 0.0, G]);
    assert!(!o.output().magnetic_disturbance);
    assert_eq!(o.output().magnetometer_confidence, 1000);
}

#[test]
fn the_field_magnitude_bounds_are_15_and_80_microtesla() {
    // Edges 0.1 µT inside and outside: 15 and 80 µT are the Earth's field's plausible range.
    assert!(ignored_at(14.9), "14.9 µT is below the range");
    assert!(!ignored_at(15.1), "15.1 µT is in the range");
    assert!(!ignored_at(79.9), "79.9 µT is in the range");
    assert!(ignored_at(80.1), "80.1 µT is above the range");
    assert!(ignored_at(360.0), "360 µT is above the range");
}

#[test]
fn a_field_too_strong_from_the_first_sample_is_ignored_and_never_learned() {
    // The board in the field from the start: the relative check alone would learn 360 µT as the
    // reference and use it. The absolute bounds must refuse it on every sample.
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    let a = [0.0, 0.0, G];
    for k in 0..=1000u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, field_of(360.0), true);
        o.update_imu(t_us, [0.0; 3], a);
        assert!(o.output().magnetic_disturbance, "flag at sample {k}");
        assert_eq!(o.output().magnetometer_confidence, 0, "confidence at {k}");
    }
    assert_eq!(o.output().yaw, 0.0, "heading from an implausible field");
}

#[test]
fn a_strong_field_stops_the_heading_and_its_recovery_resumes_it() {
    let mut o = Orientation::new(nine_axis(1.0, 0.01));
    let a = [0.0, 0.0, G];
    for k in 0..=100u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, field_of(50.0), true);
        o.update_imu(t_us, [0.0; 3], a);
    }
    // The 360 µT field now, turned by 0.5 rad about z: the heading must not follow it.
    let (s, c) = math::sin_cos(0.5);
    let f = field_of(360.0);
    let strong: Vec3 = [c * f[0] - s * f[1], s * f[0] + c * f[1], f[2]];
    for k in 101..=400u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, strong, true);
        o.update_imu(t_us, [0.0; 3], a);
        assert!(o.output().magnetic_disturbance, "flag at sample {k}");
    }
    assert!(
        abs(o.output().yaw) < 0.01,
        "yaw moved to {}",
        o.output().yaw
    );

    // Back to 50 µT: used again on the very next sample.
    o.update_mag(401 * 10_000, field_of(50.0), true);
    o.update_imu(401 * 10_000, [0.0; 3], a);
    assert!(!o.output().magnetic_disturbance);
    assert_eq!(o.output().magnetometer_confidence, 1000);
}

#[test]
fn mahony_mag_heading_error_does_not_tilt_roll_or_pitch() {
    // A level board facing north suddenly sees a 90° yaw discrepancy in a field with 63° dip.
    // The magnetometer must only correct heading around world vertical, never inject tilt torque
    // into roll or pitch.
    let mut o = Orientation::new(nine_axis(1.0, 0.05));
    let a = [0.0, 0.0, G];
    o.update_mag(0, FIELD, true);
    o.update_imu(0, [0.0; 3], a);

    // Same field magnitude and dip, rotated 90° in yaw (board thinks yaw=0, mag says yaw=-90°).
    let yawed_field = [0.0, 20.0, -40.0];
    let mut max_tilt_deg = 0.0_f32;
    for k in 1..=200u64 {
        let t_us = k * 10_000;
        o.update_mag(t_us, yawed_field, true);
        o.update_imu(t_us, [0.0; 3], a);
        let out = o.output();
        max_tilt_deg = math::max(max_tilt_deg, deg(abs(out.roll)));
        max_tilt_deg = math::max(max_tilt_deg, deg(abs(out.pitch)));
    }
    assert!(
        max_tilt_deg < 0.01,
        "magnetometer yaw error tilted roll/pitch by {max_tilt_deg} deg"
    );
    assert!(
        deg(o.output().yaw) < -15.0,
        "yaw did not move toward magnetometer heading: {} deg",
        deg(o.output().yaw)
    );
}

#[test]
fn large_magnetic_disagreement_does_not_wind_up_gyro_bias() {
    // A body-fixed hard-iron-dominated field (< 80 µT) stays constant in body axes while the board
    // turns 90°. Large heading disagreement must not wind up the Mahony integral into a fake gyro bias.
    let mut o = Orientation::new(nine_axis(1.0, 0.05));
    let a = [0.0, 0.0, G];
    let body_fixed_field = [65.0, 0.0, -25.0];
    o.update_mag(0, body_fixed_field, true);
    o.update_imu(0, [0.0; 3], a);

    // Turn 90° about z over 1 s, then hold still for 2 s with the magnetometer still stuck at +X.
    for k in 1..=300u64 {
        let t_us = k * 10_000;
        let gz = if k <= 100 {
            core::f32::consts::FRAC_PI_2
        } else {
            0.0
        };
        o.update_mag(t_us, body_fixed_field, true);
        o.update_imu(t_us, [0.0, 0.0, gz], a);
    }
    let out = o.output();
    assert!(
        abs(out.gyro_bias[2]) < 0.01,
        "gyro z bias wound up to {} rad/s",
        out.gyro_bias[2]
    );
}

#[test]
fn mag_bias_and_mag_mount_correct_hard_iron_and_rotated_magnetometer() {
    let mag_mount = Quat::from_euler_deg(0.0, 0.0, 90.0);
    let mag_bias_ut = [65.0, -5.0, 10.0];
    let cfg = OrientationConfig {
        mode: Mode::NineAxis,
        mag_mount,
        mag_bias_ut,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);

    // True board pose: level, yaw = 45°.
    let q_true = Quat::from_euler_deg(0.0, 0.0, 45.0);
    let field_imu = sensor_field(q_true, FIELD);
    // Raw magnetometer reading before mag_mount and with hard-iron bias added.
    let field_raw = math::add(mag_mount.conj().rotate(field_imu), mag_bias_ut);
    o.update_mag(0, field_raw, true);
    o.update_imu(0, [0.0; 3], [0.0, 0.0, G]);

    let out = o.output();
    assert!(!out.magnetic_disturbance);
    assert!(
        (deg(out.yaw) - 45.0).abs() < 0.5,
        "yaw {} deg, want 45",
        deg(out.yaw)
    );
}

#[test]
fn auto_gyro_bias_cancels_six_axis_yaw_drift_while_still() {
    let bias = [0.003_f32, -0.004, 0.01];
    let cfg = OrientationConfig {
        mode: Mode::SixAxis,
        auto_gyro_bias: true,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);
    let a = [0.0, 0.0, G];

    // Sit still for 8 s so the stillness bias tracker converges.
    for k in 0..=800u64 {
        o.update_imu(k * 10_000, bias, a);
    }
    let yaw_at_8s = o.output().yaw;
    assert!(
        (o.output().gyro_bias[2] - bias[2]).abs() < 0.001,
        "estimated z bias {}",
        o.output().gyro_bias[2]
    );

    // Stay still for another 12 s: yaw drift must stay negligible (vs 0.12 rad without tracking).
    for k in 801..=2000u64 {
        o.update_imu(k * 10_000, bias, a);
    }
    let drift = abs(o.output().yaw - yaw_at_8s);
    assert!(drift < 0.005, "still yaw drifted by {drift} rad over 12 s");

    // Now turn 1 rad about z at 0.5 rad/s for 2 s: bias stays frozen and the turn is exact.
    let yaw_before_turn = o.output().yaw;
    let turn_gyro = math::add(bias, [0.0, 0.0, 0.5]);
    for k in 2001..=2200u64 {
        o.update_imu(k * 10_000, turn_gyro, a);
    }
    let turned = o.output().yaw - yaw_before_turn;
    assert!((turned - 1.0).abs() < 0.01, "turned {turned} rad, want 1.0");
}

#[test]
fn placing_on_table_after_dynamic_tilt_error_settles_within_150ms() {
    // During brisk motion with high linear acceleration (accel_w = 0), gyro accumulates a ~25-45 deg
    // tilt error, then the board is placed flat and still on a table. Across 30..200 Hz, both
    // algorithms, and both auto_gyro_bias modes, tilt must settle to < 0.5 deg within 150 ms with
    // zero overshoot and zero slow visible crawl.
    for algorithm in [Algorithm::Mahony, Algorithm::Madgwick] {
        for auto_gyro_bias in [false, true] {
            for step_us in [5_000u64, 10_000u64, 20_000u64, 33_333u64] {
                let cfg = OrientationConfig {
                    algorithm,
                    mode: Mode::SixAxis,
                    kp: 1.0,
                    ki: 0.05,
                    beta: 0.1,
                    auto_gyro_bias,
                    ..OrientationConfig::default()
                };
                let mut o = Orientation::new(cfg);
                let level = [0.0, 0.0, G];
                let mut t_us = 0u64;
                o.update_imu(t_us, [0.0; 3], level);

                // 0.4 s of high-g linear acceleration (~2 g) with uncancelled roll/pitch gyro drift -> ~25 deg error.
                let shake_steps = (400_000 / step_us).max(1);
                for _ in 0..shake_steps {
                    t_us += step_us;
                    o.update_imu(t_us, [1.1, -0.7, 0.0], [0.0, 0.0, 2.0 * G]);
                }
                let err_at_landing = deg(abs(o.output().roll));
                assert!(
                    err_at_landing > 20.0,
                    "expected large dynamic tilt error at landing, got {err_at_landing} deg"
                );

                // Place level and still on the table for <= 150 ms: must settle to < 0.5 deg without overshoot.
                let landing_t = t_us;
                let mut min_roll = deg(o.output().roll);
                let mut max_pitch = deg(o.output().pitch);
                let mut settled_us = None;
                while t_us - landing_t < 150_000 {
                    t_us += step_us;
                    if t_us - landing_t > 150_000 {
                        t_us = landing_t + 150_000;
                    }
                    o.update_imu(t_us, [0.0; 3], level);
                    let out = o.output();
                    let r = deg(out.roll);
                    let p = deg(out.pitch);
                    if r < min_roll {
                        min_roll = r;
                    }
                    if p > max_pitch {
                        max_pitch = p;
                    }
                    if settled_us.is_none() && abs(r) < 0.5 && abs(p) < 0.5 {
                        settled_us = Some(t_us - landing_t);
                    }
                }
                let out = o.output();
                assert!(
                    deg(abs(out.roll)) < 0.5,
                    "{algorithm:?} auto={auto_gyro_bias} step={step_us}us: roll still {} deg after 150 ms on table",
                    deg(out.roll)
                );
                assert!(
                    deg(abs(out.pitch)) < 0.5,
                    "{algorithm:?} auto={auto_gyro_bias} step={step_us}us: pitch still {} deg after 150 ms on table",
                    deg(out.pitch)
                );
                assert!(
                    min_roll > -0.1,
                    "{algorithm:?} auto={auto_gyro_bias} step={step_us}us: roll overshot to {min_roll} deg"
                );
                assert!(
                    max_pitch < 0.1,
                    "{algorithm:?} auto={auto_gyro_bias} step={step_us}us: pitch overshot to {max_pitch} deg"
                );
                assert!(
                    settled_us.is_some_and(|us| us <= 150_000),
                    "{algorithm:?} auto={auto_gyro_bias} step={step_us}us: never settled within 150 ms"
                );
            }
        }
    }
}

#[test]
fn noisy_table_and_hand_held_stop_settle_within_150ms() {
    // Realistic MEMS rest noise (~0.15-0.25 m/s^2 sample-to-sample accel delta) and hand-held
    // micro-tremor (0.07 rad/s gyro) must not drop the filter back to a multi-second crawl.
    let mut rng = Rng::new(4242);
    for (label, gyro_tremor, accel_noise, max_err_deg) in [
        ("noisy_table", [0.008_f32, -0.006, 0.01], 0.15_f32, 0.5_f32),
        ("hand_held", [0.05_f32, -0.04, 0.03], 0.15_f32, 1.5_f32),
    ] {
        let cfg = OrientationConfig {
            mode: Mode::SixAxis,
            kp: 1.0,
            ki: 0.05,
            auto_gyro_bias: true,
            ..OrientationConfig::default()
        };
        let mut o = Orientation::new(cfg);
        let step_us = 10_000u64;
        let mut t_us = 0u64;
        o.update_imu(t_us, [0.0; 3], [0.0, 0.0, G]);

        // 0.4 s aggressive motion -> ~25 deg roll / -16 deg pitch error.
        for _ in 0..40 {
            t_us += step_us;
            o.update_imu(t_us, [1.1, -0.7, 0.5], [0.0, 0.0, 2.0 * G]);
        }
        assert!(deg(abs(o.output().roll)) > 20.0);

        // Stop for 150 ms with realistic sensor noise / hand tremor.
        for _ in 0..15 {
            t_us += step_us;
            let a = [
                rng.signed() * accel_noise,
                rng.signed() * accel_noise,
                G + rng.signed() * accel_noise,
            ];
            o.update_imu(t_us, gyro_tremor, a);
        }
        let out = o.output();
        assert!(
            deg(abs(out.roll)) < max_err_deg && deg(abs(out.pitch)) < max_err_deg,
            "{label}: roll={} pitch={} deg after 150 ms (want < {max_err_deg})",
            deg(out.roll),
            deg(out.pitch)
        );
    }
}

#[test]
fn auto_gyro_bias_locks_quickly_and_holds_zero_stationary_yaw_drift() {
    let bias = [0.008_f32, -0.006, 0.015];
    let cfg = OrientationConfig {
        mode: Mode::SixAxis,
        kp: 1.0,
        ki: 0.05,
        auto_gyro_bias: true,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);
    let level = [0.0, 0.0, G];

    // Sit still for just 1.0 s at 30 Hz: initial bias must lock quickly.
    let step_us = 33_333u64;
    let mut t_us = 0u64;
    o.update_imu(t_us, bias, level);
    for _ in 0..30 {
        t_us += step_us;
        o.update_imu(t_us, bias, level);
    }
    let out_1s = o.output();
    assert!(
        (out_1s.gyro_bias[2] - bias[2]).abs() < 0.002,
        "z bias after 1 s: {} vs {}",
        out_1s.gyro_bias[2],
        bias[2]
    );
    let yaw_at_1s = out_1s.yaw;

    // Stay still for 10 more seconds: stationary yaw drift must be effectively zero.
    for _ in 0..300 {
        t_us += step_us;
        o.update_imu(t_us, bias, level);
    }
    let drift = abs(o.output().yaw - yaw_at_1s);
    assert!(
        drift < 1e-4,
        "stationary yaw drifted by {drift} rad over 10 s"
    );

    // Real 1.0 rad turn at 1.0 rad/s (30 Hz) must stay accurate.
    let yaw_before = o.output().yaw;
    let turn = math::add(bias, [0.0, 0.0, 1.0]);
    for _ in 0..30 {
        t_us += step_us;
        o.update_imu(t_us, turn, level);
    }
    let turned = o.output().yaw - yaw_before;
    assert!(
        (turned - 1.0).abs() < 0.02,
        "turned {turned} rad at 30 Hz, want ~1.0"
    );
}

/// A gyroscope bias as a still log of a board gives it (rad/s).
const BENCH_GYRO_BIAS: Vec3 = [0.0016, -0.0047, 0.0036];

/// The turn rate about z (rad/s) of a drive at `t` s: turns of up to 480 °/s each way, a pause
/// of 1.5 s, slower turns, and a final hold.
fn drive_rate(t: f32) -> f32 {
    let fast = 480.0_f32.to_radians();
    match t {
        t if t < 6.0 => fast * sin_cos(core::f32::consts::TAU * t / 1.5).0,
        t if t < 7.5 => 0.0,
        t if t < 13.5 => 0.25 * fast * sin_cos(core::f32::consts::TAU * (t - 7.5) / 2.0).0 + 0.3,
        _ => 0.0,
    }
}

#[test]
fn a_fast_turn_read_at_200_hz_is_followed_within_half_a_degree() {
    // A level board, 8 s still and then turned through `drive_rate` at 200 Hz, with a BMI088's
    // noise (gyroscope 0.014 °/s/√Hz, accelerometer 175 µg/√Hz) and a bias. Each step turns by the
    // mean of its two rates; the rate at its end alone leads by half a step's angle, 1.2° here.
    let cfg = OrientationConfig {
        mode: Mode::SixAxis,
        auto_gyro_bias: true,
        ..OrientationConfig::default()
    };
    let mut o = Orientation::new(cfg);
    let mut rng = Rng::new(7);
    let step_us = 5_000u64;
    let dt = step_us as f32 * 1e-6;
    // At 200 Hz a noise density n gives a sample spread of n·√100; a uniform draw of half-width w
    // has a spread of w/√3.
    let gyro_w = 0.014_f32.to_radians() * 10.0 * sqrt(3.0);
    let accel_w = 175e-6 * G * 10.0 * sqrt(3.0);
    let still = 1600u64;
    let mut psi = 0.0_f32;
    let mut start = None;
    let mut worst = 0.0_f32;
    for k in 0..=still + 14 * 200 {
        let t = k.saturating_sub(still) as f32 * dt;
        let rate = if k > still { drive_rate(t) } else { 0.0 };
        if k > still {
            psi += 0.5 * (drive_rate(t - dt) + rate) * dt;
        }
        let gyro: Vec3 = core::array::from_fn(|i| {
            [0.0, 0.0, rate][i] + BENCH_GYRO_BIAS[i] + gyro_w * rng.signed()
        });
        let accel: Vec3 = core::array::from_fn(|i| [0.0, 0.0, G][i] + accel_w * rng.signed());
        o.update_imu(k * step_us, gyro, accel);
        if k < still {
            continue;
        }
        let yaw = o.output().yaw;
        let (y0, p0) = *start.get_or_insert((yaw, psi));
        worst = math::max(worst, abs(deg(wrap_pi((yaw - y0) - (psi - p0)))));
    }
    assert!(worst < 0.5, "yaw off the turn by up to {worst}°");
}
