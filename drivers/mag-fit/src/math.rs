//! The few numerics the fit needs, without `std`.

/// √x by Newton's method from the exponent halved. NaN for a negative x.
pub(crate) fn sqrt(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    if x == 0.0 || x.is_infinite() {
        return x;
    }
    // Halving the exponent gives a start within a factor of two.
    let mut r = f64::from_bits((x.to_bits() >> 1) + (1023u64 << 51));
    for _ in 0..8 {
        r = 0.5 * (r + x / r);
    }
    r
}

/// ∛x for x ≥ 0.
pub(crate) fn cbrt(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 || x.is_infinite() {
        return x;
    }
    let mut r = f64::from_bits(x.to_bits() / 3 + (1023u64 << 52) / 3 * 2);
    for _ in 0..60 {
        let next = (2.0 * r + x / (r * r)) / 3.0;
        if next == r {
            break;
        }
        r = next;
    }
    r
}

pub(crate) fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(crate) fn scale3(a: [f64; 3], k: f64) -> [f64; 3] {
    a.map(|e| e * k)
}

pub(crate) fn mul3v(m: &[[f64; 3]; 3], v: [f64; 3]) -> [f64; 3] {
    [dot3(m[0], v), dot3(m[1], v), dot3(m[2], v)]
}

/// The inverse of a 3×3 matrix, or `None` when it is singular.
pub(crate) fn inverse3(m: &[[f64; 3]; 3]) -> Option<[[f64; 3]; 3]> {
    let c = |r: usize, k: usize| {
        let (r1, r2) = ((r + 1) % 3, (r + 2) % 3);
        let (k1, k2) = ((k + 1) % 3, (k + 2) % 3);
        m[r1][k1] * m[r2][k2] - m[r1][k2] * m[r2][k1]
    };
    let det = m[0][0] * c(0, 0) + m[0][1] * c(0, 1) + m[0][2] * c(0, 2);
    let size = m.iter().flatten().fold(0.0f64, |a, e| a.max(e.abs()));
    if det.is_nan() || det.abs() <= 1e-12 * size * size * size {
        return None;
    }
    let mut out = [[0.0; 3]; 3];
    for (r, row) in out.iter_mut().enumerate() {
        for (k, e) in row.iter_mut().enumerate() {
            // The adjugate is the cofactors transposed.
            *e = c(k, r) / det;
        }
    }
    Some(out)
}

/// The eigenvalues of a symmetric N×N matrix, and its eigenvectors as the columns of the second,
/// by cyclic Jacobi rotations.
pub(crate) fn eigen<const N: usize>(mut a: [[f64; N]; N]) -> ([f64; N], [[f64; N]; N]) {
    let mut v = [[0.0; N]; N];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..100 {
        let diag: f64 = (0..N).map(|i| a[i][i].abs()).sum();
        let off: f64 = a
            .iter()
            .enumerate()
            .map(|(i, row)| row[i + 1..].iter().map(|e| e.abs()).sum::<f64>())
            .sum();
        if off <= 1e-17 * diag {
            break;
        }
        for p in 0..N {
            for q in p + 1..N {
                if a[p][q] == 0.0 {
                    continue;
                }
                let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
                let t = theta.signum() / (theta.abs() + sqrt(theta * theta + 1.0));
                let c = 1.0 / sqrt(t * t + 1.0);
                let s = t * c;
                // a ← Jᵀ a J, v ← v J, with J the rotation in the p, q plane.
                for row in a.iter_mut() {
                    let (kp, kq) = (row[p], row[q]);
                    row[p] = c * kp - s * kq;
                    row[q] = s * kp + c * kq;
                }
                for k in 0..N {
                    let (pk, qk) = (a[p][k], a[q][k]);
                    a[p][k] = c * pk - s * qk;
                    a[q][k] = s * pk + c * qk;
                }
                for row in v.iter_mut() {
                    let (vp, vq) = (row[p], row[q]);
                    row[p] = c * vp - s * vq;
                    row[q] = s * vp + c * vq;
                }
            }
        }
    }
    let mut values = [0.0; N];
    for (i, value) in values.iter_mut().enumerate() {
        *value = a[i][i];
    }
    (values, v)
}

/// The index of the smallest of `values`.
pub(crate) fn smallest<const N: usize>(values: &[f64; N]) -> usize {
    (0..N)
        .min_by(|&i, &j| values[i].total_cmp(&values[j]))
        .unwrap_or(0)
}

/// The eigenvalues and eigenvectors of a symmetric 3×3 matrix.
pub(crate) fn eigen3(a: [[f64; 3]; 3]) -> ([f64; 3], [[f64; 3]; 3]) {
    eigen(a)
}
