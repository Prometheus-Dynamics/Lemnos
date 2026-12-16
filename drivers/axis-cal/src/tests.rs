use super::*;
use std::collections::HashMap;

fn settings(pairs: &[(&'static str, f64)]) -> HashMap<&'static str, f64> {
    pairs.iter().copied().collect()
}

fn full() -> HashMap<&'static str, f64> {
    let c = Correction::new(
        Sensor::Accel,
        [0.1, -0.2, 0.3],
        [[1.02, 0.01, 0.0], [0.01, 0.98, -0.02], [0.0, -0.02, 1.0]],
    )
    .unwrap();
    c.values().into_iter().collect()
}

#[test]
fn a_reading_is_the_matrix_times_the_sample_less_its_offset() {
    let c = Correction::new(
        Sensor::Accel,
        [1.0, 2.0, 3.0],
        [[2.0, 0.0, 0.0], [0.0, 1.0, 0.5], [0.0, 0.0, 0.5]],
    )
    .unwrap();
    assert_eq!(c.apply([2.0, 4.0, 7.0]), [2.0, 4.0, 2.0]);
    assert_eq!(apply(None, [2.0, 4.0, 7.0]), [2.0, 4.0, 7.0]);
    assert_eq!(apply(Some(&c), [2.0, 4.0, 7.0]), [2.0, 4.0, 2.0]);
    assert_eq!(
        Correction::identity(Sensor::Accel).apply([0.5, -9.8, 3.0]),
        [0.5, -9.8, 3.0]
    );
}

#[test]
fn raw_of_gives_back_the_sample_to_an_f32_rounding() {
    let c = Correction::from_settings(Sensor::Accel, |k| full().get(k).copied())
        .unwrap()
        .unwrap();
    for raw in [
        [9.81f32, 0.0, 0.0],
        [-0.3, 9.7, 0.4],
        [0.00005, -0.00002, 0.00003],
        [100.0, -50.0, 25.0],
    ] {
        let back = c.raw_of(c.apply(raw));
        for (b, r) in back.iter().zip(raw) {
            assert!(
                (b - r).abs() <= 2e-6 * r.abs().max(1.0),
                "{back:?} for {raw:?}"
            );
        }
    }
}

#[test]
fn none_set_is_uncalibrated_and_all_twelve_round_trip() {
    assert_eq!(Correction::from_settings(Sensor::Accel, |_| None), Ok(None));
    let values = full();
    let c = Correction::from_settings(Sensor::Accel, |k| values.get(k).copied())
        .unwrap()
        .unwrap();
    let again: HashMap<_, _> = c.values().into_iter().collect();
    for key in ACCEL_KEYS {
        assert!((again[key] - values[key]).abs() < 1e-6, "{key}");
    }
}

#[test]
fn some_but_not_all_is_refused_by_the_first_missing() {
    let mut values = full();
    values.remove("accel_cal_matrix_yz");
    values.remove("accel_cal_matrix_zz");
    let err = Correction::from_settings(Sensor::Accel, |k| values.get(k).copied()).unwrap_err();
    assert_eq!(err, Invalid::Missing("accel_cal_matrix_yz"));
    assert_eq!((err.key(), err.code()), ("accel_cal_matrix_yz", "missing"));
    let only_one = settings(&[("accel_cal_offset_y", 0.1)]);
    assert_eq!(
        Correction::from_settings(Sensor::Accel, |k| only_one.get(k).copied()),
        Err(Invalid::Missing("accel_cal_offset_x"))
    );
}

#[test]
fn a_value_not_a_number_or_a_matrix_without_a_fair_inverse_is_refused() {
    let mut values = full();
    values.insert("accel_cal_offset_z", f64::NAN);
    assert_eq!(
        Correction::from_settings(Sensor::Accel, |k| values.get(k).copied()),
        Err(Invalid::NotFinite("accel_cal_offset_z"))
    );
    values.insert("accel_cal_offset_z", f64::INFINITY);
    assert_eq!(
        Correction::from_settings(Sensor::Accel, |k| values.get(k).copied()),
        Err(Invalid::NotFinite("accel_cal_offset_z"))
    );
    // det 0.27: too far from one.
    assert_eq!(
        Correction::new(
            Sensor::Accel,
            [0.0; 3],
            [[0.3, 0.0, 0.0], [0.0, 0.9, 0.0], [0.0, 0.0, 1.0]]
        ),
        Err(Invalid::Determinant(Sensor::Accel))
    );
    // det 2.4.
    assert_eq!(
        Correction::new(
            Sensor::Accel,
            [0.0; 3],
            [[2.4, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        ),
        Err(Invalid::Determinant(Sensor::Accel))
    );
    // A mirror: det -1.
    assert_eq!(
        Correction::new(
            Sensor::Accel,
            [0.0; 3],
            [[-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        ),
        Err(Invalid::Determinant(Sensor::Accel))
    );
    assert!(
        Correction::new(
            Sensor::Accel,
            [0.0; 3],
            [[0.5, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        )
        .is_ok()
    );
    assert!(
        Correction::new(
            Sensor::Accel,
            [0.0; 3],
            [[2.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]
        )
        .is_ok()
    );
}

#[test]
fn the_words_name_the_key() {
    let s = std::format!("{}", Invalid::Missing("accel_cal_offset_x"));
    assert!(
        s.starts_with("accel_cal_offset_x: ") && s.contains("all twelve"),
        "{s}"
    );
    assert_eq!(
        Invalid::Determinant(Sensor::Accel).key(),
        "accel_cal_matrix_xx"
    );
}

#[test]
fn the_id_follows_the_values_and_none_is_zero() {
    let a = Correction::from_settings(Sensor::Accel, |k| full().get(k).copied())
        .unwrap()
        .unwrap();
    let b = Correction::from_settings(Sensor::Accel, |k| full().get(k).copied())
        .unwrap()
        .unwrap();
    assert_eq!(a.id(), b.id());
    assert_ne!(a.id(), UNCALIBRATED);
    assert_eq!(id_of(None), UNCALIBRATED);
    assert_eq!(id_of(Some(&a)), a.id());
    let mut changed = full();
    changed.insert("accel_cal_matrix_zy", -0.0201);
    let c = Correction::from_settings(Sensor::Accel, |k| changed.get(k).copied())
        .unwrap()
        .unwrap();
    assert_ne!(a.id(), c.id());
    assert_ne!(Correction::identity(Sensor::Accel).id(), UNCALIBRATED);
    // Fixed, so a board and a tool agree on it: the identity's FNV-1a over its 48 bytes.
    assert_eq!(Correction::identity(Sensor::Accel).id(), 0x1da9_88e8);
}

#[test]
fn each_sensor_names_its_own_twelve() {
    assert_eq!(Sensor::Gyro.keys()[0], "gyro_cal_offset_x");
    assert_eq!(Sensor::Mag.keys()[11], "mag_cal_matrix_zz");
    assert_eq!(ACCEL_KEYS[7], "accel_cal_matrix_yy");
    // A device with both: each sensor reads only its own.
    let mut values = full();
    values.extend(
        Correction::new(
            Sensor::Gyro,
            [0.01, 0.0, -0.02],
            [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        )
        .unwrap()
        .values(),
    );
    let accel = Correction::from_settings(Sensor::Accel, |k| values.get(k).copied())
        .unwrap()
        .unwrap();
    let gyro = Correction::from_settings(Sensor::Gyro, |k| values.get(k).copied())
        .unwrap()
        .unwrap();
    assert_eq!(accel.offset(), [0.1, -0.2, 0.3]);
    assert_eq!(gyro.offset(), [0.01, 0.0, -0.02]);
    assert_eq!(gyro.sensor(), Sensor::Gyro);
    assert_eq!(
        Correction::from_settings(Sensor::Mag, |k| values.get(k).copied()),
        Ok(None)
    );
    assert_eq!(Invalid::Determinant(Sensor::Mag).key(), "mag_cal_matrix_xx");
}

#[test]
fn a_hash_of_zero_is_never_an_id() {
    assert_eq!(crate::not_uncalibrated(0), 1);
    assert_eq!(crate::not_uncalibrated(1), 1);
    assert_eq!(crate::not_uncalibrated(0x1da9_88e8), 0x1da9_88e8);
}
