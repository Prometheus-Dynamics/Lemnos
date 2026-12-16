use super::*;
use std::vec::Vec;

/// A board turned through every orientation: `n` field directions spread evenly over the
/// sphere (a Fibonacci lattice).
fn directions(n: usize) -> Vec<Sample> {
    let golden = core::f64::consts::PI * (3.0 - 5.0f64.sqrt());
    (0..n)
        .map(|i| {
            let z = 1.0 - 2.0 * (i as f64 + 0.5) / n as f64;
            let r = (1.0 - z * z).sqrt();
            let a = golden * i as f64;
            [r * a.cos(), r * a.sin(), z]
        })
        .collect()
}

/// Repeatable noise in ±`amp`.
struct Noise(u64);
impl Noise {
    fn next(&mut self, amp: f64) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * amp
    }
}

/// A board's soft iron: symmetric, determinant 1.
fn stretch() -> [[f64; 3]; 3] {
    let s: [[f64; 3]; 3] = [[1.08, 0.04, -0.02], [0.04, 0.95, 0.03], [-0.02, 0.03, 1.0]];
    let det = s[0][0] * (s[1][1] * s[2][2] - s[1][2] * s[2][1])
        - s[0][1] * (s[1][0] * s[2][2] - s[1][2] * s[2][0])
        + s[0][2] * (s[1][0] * s[2][1] - s[1][1] * s[2][0]);
    let k = det.cbrt();
    s.map(|r| r.map(|e| e / k))
}

/// What the magnetometer reads: the field `field` along each direction, stretched by `s`,
/// moved by `offset`, plus noise.
fn readings(
    dirs: &[Sample],
    field: f64,
    s: &[[f64; 3]; 3],
    offset: Sample,
    noise: f64,
) -> Vec<Sample> {
    let mut rng = Noise(7);
    dirs.iter()
        .map(|u| {
            let b = u.map(|e| e * field);
            let m = math::mul3v(s, b);
            [
                m[0] + offset[0] + rng.next(noise),
                m[1] + offset[1] + rng.next(noise),
                m[2] + offset[2] + rng.next(noise),
            ]
        })
        .collect()
}

fn fit_of(samples: &[Sample]) -> Result<Fit, FitError> {
    let mut acc = Accumulator::new(samples[0], 50.0);
    for m in samples {
        acc.add(*m);
    }
    acc.fit()
}

const OFFSET: Sample = [59.5, -22.9, -26.3];

#[test]
fn an_exact_capture_gives_back_the_offset_the_soft_iron_and_the_field() {
    let s = stretch();
    let samples = readings(&directions(400), 48.0, &s, OFFSET, 0.0);
    let fit = fit_of(&samples).unwrap();
    for i in 0..3 {
        assert!(
            (fit.offset_ut[i] - OFFSET[i]).abs() < 1e-6,
            "{:?}",
            fit.offset_ut
        );
    }
    assert!((fit.field_ut - 48.0).abs() < 1e-6, "{}", fit.field_ut);
    // W undoes the stretch: W S is the identity.
    for (i, row) in fit.soft_iron.iter().enumerate() {
        for j in 0..3 {
            let ws: f64 = row.iter().zip(&s).map(|(w, s_row)| w * s_row[j]).sum();
            let want = if i == j { 1.0 } else { 0.0 };
            assert!((ws - want).abs() < 1e-6, "W S [{i}][{j}] = {ws}");
        }
    }
    let q = fit.quality(samples.iter().copied());
    assert!(q.spread < 1e-9 && q.octants == 0xff, "{q:?}");
    assert_eq!(fit.check(&q, &Rules::default()), Ok(()));
}

#[test]
fn no_soft_iron_fits_as_the_identity() {
    let id = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    let fit = fit_of(&readings(&directions(300), 50.0, &id, OFFSET, 0.0)).unwrap();
    for i in 0..3 {
        for j in 0..3 {
            assert!((fit.soft_iron[i][j] - id[i][j]).abs() < 1e-6);
        }
    }
}

#[test]
fn a_noisy_capture_passes_with_its_noise_in_the_spread() {
    let samples = readings(&directions(600), 50.0, &stretch(), OFFSET, 1.2);
    let fit = fit_of(&samples).unwrap();
    for i in 0..3 {
        assert!(
            (fit.offset_ut[i] - OFFSET[i]).abs() < 0.3,
            "{:?}",
            fit.offset_ut
        );
    }
    let q = fit.quality(samples.iter().copied());
    assert!(q.spread > 0.002 && q.spread < 0.02, "{q:?}");
    assert_eq!(fit.check(&q, &Rules::default()), Ok(()));
}

#[test]
fn a_board_turned_about_one_axis_does_not_fix_an_ellipsoid() {
    // Flat on a turntable: the field's direction only sweeps a cone.
    let circle: Vec<Sample> = (0..360)
        .map(|d| {
            let a = (d as f64).to_radians();
            [
                20.0 * a.cos() + OFFSET[0],
                20.0 * a.sin() + OFFSET[1],
                -45.0 + OFFSET[2],
            ]
        })
        .collect();
    assert_eq!(fit_of(&circle), Err(FitError::Degenerate));
}

#[test]
fn a_half_turned_board_is_refused_by_the_directions_it_missed() {
    let half: Vec<Sample> = directions(800).into_iter().filter(|u| u[2] > 0.1).collect();
    let samples = readings(&half, 50.0, &stretch(), OFFSET, 0.0);
    let fit = fit_of(&samples).unwrap();
    let q = fit.quality(samples.iter().copied());
    let refused = fit.check(&q, &Rules::default());
    assert_eq!(refused, Err(Refusal::MissedDirections(0xf0)));
    let said = std::format!("{}", refused.unwrap_err());
    assert!(said.contains("+x+y-z") && said.contains("-x-y-z"), "{said}");
}

#[test]
fn a_field_that_moved_while_turning_is_refused_by_its_spread() {
    let dirs = directions(600);
    let mut samples = readings(&dirs, 50.0, &stretch(), OFFSET, 0.0);
    // A third of the way through, something on the bench adds 12 µT along x.
    for m in samples.iter_mut().skip(200).take(200) {
        m[0] += 12.0;
    }
    let fit = fit_of(&samples).unwrap();
    let q = fit.quality(samples.iter().copied());
    assert!(
        matches!(
            fit.check(&q, &Rules::default()),
            Err(Refusal::Spread { .. })
        ),
        "{q:?}"
    );
}

#[test]
fn too_few_samples_and_too_strong_a_stretch_are_refused() {
    let samples = readings(&directions(100), 50.0, &stretch(), OFFSET, 0.0);
    let fit = fit_of(&samples).unwrap();
    let q = fit.quality(samples.iter().copied());
    assert_eq!(
        fit.check(&q, &Rules::default()),
        Err(Refusal::TooFewSamples {
            have: 100,
            need: 300
        })
    );
    let k = 4.0f64.cbrt();
    let squash = [
        [2.0 / k, 0.0, 0.0],
        [0.0, 1.0 / k, 0.0],
        [0.0, 0.0, 0.5 * 2.0 / k],
    ];
    let samples = readings(&directions(400), 50.0, &squash, OFFSET, 0.0);
    let fit = fit_of(&samples).unwrap();
    let q = fit.quality(samples.iter().copied());
    assert!(matches!(
        fit.check(&q, &Rules::default()),
        Err(Refusal::SoftIron { .. })
    ));
    assert_eq!(fit_of(&samples[..5]), Err(FitError::TooFewSamples(5)));
}

#[test]
fn an_axis_the_chip_could_not_measure_is_left_out() {
    let mut samples = readings(&directions(400), 50.0, &stretch(), OFFSET, 0.0);
    let clean = fit_of(&samples).unwrap();
    samples.insert(10, [f64::NAN, 1.0, 2.0]);
    samples.insert(20, [1.0, f64::INFINITY, 2.0]);
    let mut acc = Accumulator::new(OFFSET, 50.0);
    for m in &samples {
        acc.add(*m);
    }
    assert_eq!(acc.count(), 400);
    let fit = acc.fit().unwrap();
    assert!((fit.offset_ut[0] - clean.offset_ut[0]).abs() < 1e-9);
    assert_eq!(fit.quality(samples.iter().copied()).samples, 400);
}

#[test]
fn the_settings_name_the_offset_and_the_matrix() {
    let fit = fit_of(&readings(&directions(400), 50.0, &stretch(), OFFSET, 0.0)).unwrap();
    let set = fit.settings();
    assert_eq!(set[0].0, "mag_bias_x_ut");
    assert!((set[0].1 - OFFSET[0]).abs() < 1e-6);
    assert_eq!(set[6], ("mag_soft_iron_xy", fit.soft_iron[0][1]));
    assert_eq!(set[8], ("mag_soft_iron_yz", fit.soft_iron[1][2]));
}

#[test]
fn the_numerics_match_std() {
    for x in [1e-9, 0.25, 2.0, 3600.0, 1.7e12] {
        assert!((math::sqrt(x) - x.sqrt()).abs() <= 1e-12 * x.sqrt(), "{x}");
        assert!((math::cbrt(x) - x.cbrt()).abs() <= 1e-12 * x.cbrt(), "{x}");
    }
    assert!(math::sqrt(-1.0).is_nan());
    let a = [[4.0, 1.0, 0.5], [1.0, 3.0, 0.2], [0.5, 0.2, 2.0]];
    let (values, v) = math::eigen3(a);
    for n in 0..3 {
        let col = [v[0][n], v[1][n], v[2][n]];
        let av = math::mul3v(&a, col);
        for i in 0..3 {
            assert!((av[i] - values[n] * col[i]).abs() < 1e-12);
        }
    }
    let inv = math::inverse3(&a).unwrap();
    let id = math::mul3v(&inv, math::mul3v(&a, [1.0, 2.0, 3.0]));
    assert!((id[2] - 3.0).abs() < 1e-12);
    assert!(math::inverse3(&[[1.0, 2.0, 3.0], [2.0, 4.0, 6.0], [0.0, 0.0, 1.0]]).is_none());
}
