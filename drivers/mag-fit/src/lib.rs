//! A magnetometer's hard- and soft-iron fit, from a capture taken while the board is turned
//! slowly through every orientation.
//!
//! Turned in a steady field, a perfect magnetometer's readings lie on a sphere centred on zero.
//! Iron and currents on the board move the centre (hard iron, an offset) and stretch the sphere
//! into an ellipsoid (soft iron). The fit finds the ellipsoid
//!
//! ```text
//! a x² + b y² + c z² + 2d xy + 2e xz + 2f yz + 2g x + 2h y + 2i z + j = 0
//! ```
//!
//! whose ten terms, as a unit vector, leave the least squared residual over the samples (the
//! smallest eigenvector of the sums), and and from it the offset `o` and a symmetric matrix `W` with
//! determinant 1 such that `W (m − o)` lies on a sphere. The sphere's radius is the field's
//! strength. `W` keeps the volume, so a board with no soft iron gets the identity.
//!
//! [`Accumulator`] takes the samples one at a time and keeps only the sums the least squares
//! needs: no allocation, and the samples need not be held. [`Fit::quality`] takes them again to
//! judge the fit. [`Fit::check`] refuses one that is not good enough to use, by name: too few
//! samples, a direction the turning missed, a corrected radius that spreads too far, or a soft
//! iron no board has.
//!
//! The fit is the caller's to store. The orientation driver takes it as the settings
//! [`Fit::settings`] names (`mag_bias_*_ut` and `mag_soft_iron_*`).

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod math;
#[cfg(test)]
mod tests;

use core::fmt;

/// A sample: the field on x, y and z, in µT.
pub type Sample = [f64; 3];

/// The quadric's ten terms.
const TERMS: usize = 10;

/// The least-squares sums of a capture.
#[derive(Debug, Clone)]
pub struct Accumulator {
    reference: Sample,
    scale: f64,
    normal: [[f64; TERMS]; TERMS],
    count: u32,
}

impl Default for Accumulator {
    fn default() -> Self {
        Self::new([0.0; 3], 50.0)
    }
}

impl Accumulator {
    /// Sums that work on `(m − reference) / scale`, so the numbers stay near 1. Any reference
    /// and scale give the same fit; one near the capture's centre and field keeps it exact. The
    /// default is zero and 50 µT.
    #[must_use]
    pub fn new(reference: Sample, scale: f64) -> Self {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            50.0
        };
        Self {
            reference,
            scale,
            normal: [[0.0; TERMS]; TERMS],
            count: 0,
        }
    }

    /// Adds a sample. One with a NaN or an infinity is skipped: the magnetometer reads an axis it
    /// cannot measure as NaN.
    pub fn add(&mut self, sample: Sample) {
        if sample.iter().any(|v| !v.is_finite()) {
            return;
        }
        let [x, y, z] = self.local(sample);
        let row = [
            x * x,
            y * y,
            z * z,
            2.0 * x * y,
            2.0 * x * z,
            2.0 * y * z,
            2.0 * x,
            2.0 * y,
            2.0 * z,
            1.0,
        ];
        for (i, ri) in row.iter().enumerate() {
            for (j, rj) in row.iter().enumerate().skip(i) {
                self.normal[i][j] += ri * rj;
            }
        }
        self.count = self.count.saturating_add(1);
    }

    /// How many samples were added.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.count
    }

    fn local(&self, m: Sample) -> Sample {
        [
            (m[0] - self.reference[0]) / self.scale,
            (m[1] - self.reference[1]) / self.scale,
            (m[2] - self.reference[2]) / self.scale,
        ]
    }

    /// The ellipsoid through the samples, as an offset and a soft-iron matrix.
    pub fn fit(&self) -> Result<Fit, FitError> {
        if self.count < TERMS as u32 - 1 {
            return Err(FitError::TooFewSamples(self.count));
        }
        let mut normal = self.normal;
        for i in 0..TERMS {
            for j in 0..i {
                normal[i][j] = normal[j][i];
            }
        }
        let (values, vectors) = math::eigen(normal);
        let low = math::smallest(&values);
        let mut p = [0.0; TERMS];
        for (i, e) in p.iter_mut().enumerate() {
            *e = vectors[i][low];
        }
        // The vector's sign is free: take the one with a positive quadratic part.
        if p[0] + p[1] + p[2] < 0.0 {
            p = p.map(|e| -e);
        }
        let a = [[p[0], p[3], p[4]], [p[3], p[1], p[5]], [p[4], p[5], p[2]]];
        let v = [p[6], p[7], p[8]];
        let a_inv = math::inverse3(&a).ok_or(FitError::Degenerate)?;
        // The centre: the gradient of the quadric is zero there.
        let c = math::scale3(math::mul3v(&a_inv, v), -1.0);
        // (m − c)ᵀ A (m − c) = cᵀ A c − j.
        let k = math::dot3(c, math::mul3v(&a, c)) - p[9];
        if !(k.is_finite() && k > 0.0) {
            return Err(FitError::NotAnEllipsoid);
        }
        let m = a.map(|row| row.map(|e| e / k));
        let (values, vectors) = math::eigen3(m);
        if values.iter().any(|l| !(l.is_finite() && *l > 0.0)) {
            return Err(FitError::NotAnEllipsoid);
        }
        // Semi-axes 1/√λ. The radius is their geometric mean, so W keeps the volume.
        let axes = values.map(|l| 1.0 / math::sqrt(l));
        let radius = math::cbrt(axes[0] * axes[1] * axes[2]);
        let roots = values.map(|l| math::sqrt(l) * radius);
        let mut w = [[0.0; 3]; 3];
        for (i, row) in w.iter_mut().enumerate() {
            for (j, e) in row.iter_mut().enumerate() {
                *e = (0..3)
                    .map(|n| vectors[i][n] * roots[n] * vectors[j][n])
                    .sum();
            }
        }
        let mut axes_ut = axes.map(|r| r * self.scale);
        axes_ut.sort_unstable_by(f64::total_cmp);
        Ok(Fit {
            offset_ut: [
                self.reference[0] + c[0] * self.scale,
                self.reference[1] + c[1] * self.scale,
                self.reference[2] + c[2] * self.scale,
            ],
            soft_iron: w,
            field_ut: radius * self.scale,
            axes_ut,
            samples: self.count,
        })
    }
}

/// Why no ellipsoid came out of a capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FitError {
    /// Fewer samples than the nine terms need.
    TooFewSamples(u32),
    /// The samples do not pin the terms down: they lie in a plane or along a line, as a board
    /// turned about one axis only gives.
    Degenerate,
    /// The best quadric is not an ellipsoid.
    NotAnEllipsoid,
}

impl fmt::Display for FitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooFewSamples(n) => {
                write!(f, "{n} samples: the fit needs at least {}", TERMS - 1)
            }
            Self::Degenerate => f.write_str(
                "the samples do not fix an ellipsoid: turn the board about more than one axis",
            ),
            Self::NotAnEllipsoid => f.write_str(
                "the samples do not lie on an ellipsoid: was the board turned near iron or a magnet?",
            ),
        }
    }
}

impl core::error::Error for FitError {}

/// A fit: corrected = `soft_iron` × (m − `offset_ut`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    /// The hard-iron offset, in µT.
    pub offset_ut: Sample,
    /// The soft-iron matrix: symmetric, determinant 1.
    pub soft_iron: [[f64; 3]; 3],
    /// The field's strength the corrected samples lie at, in µT.
    pub field_ut: f64,
    /// The ellipsoid's semi-axes, shortest first, in µT.
    pub axes_ut: [f64; 3],
    /// The samples the fit was made from.
    pub samples: u32,
}

impl Fit {
    /// A sample corrected by the fit.
    #[must_use]
    pub fn correct(&self, m: Sample) -> Sample {
        let d = [
            m[0] - self.offset_ut[0],
            m[1] - self.offset_ut[1],
            m[2] - self.offset_ut[2],
        ];
        math::mul3v(&self.soft_iron, d)
    }

    /// How well the fit holds over `samples` (the capture again).
    #[must_use]
    pub fn quality(&self, samples: impl IntoIterator<Item = Sample>) -> Quality {
        let mut n = 0u32;
        let (mut sum, mut sum2) = (0.0, 0.0);
        let mut octants = 0u8;
        for m in samples {
            if m.iter().any(|v| !v.is_finite()) {
                continue;
            }
            let c = self.correct(m);
            let r = math::sqrt(math::dot3(c, c));
            n += 1;
            sum += r;
            sum2 += r * r;
            let bit = usize::from(c[0] < 0.0)
                | usize::from(c[1] < 0.0) << 1
                | usize::from(c[2] < 0.0) << 2;
            octants |= 1 << bit;
        }
        let mean = if n == 0 { 0.0 } else { sum / f64::from(n) };
        let var = if n == 0 {
            0.0
        } else {
            (sum2 / f64::from(n) - mean * mean).max(0.0)
        };
        Quality {
            samples: n,
            radius_ut: mean,
            spread: if mean > 0.0 {
                math::sqrt(var) / mean
            } else {
                f64::INFINITY
            },
            octants,
        }
    }

    /// Refuses a fit not good enough to use, by the first rule it breaks.
    pub fn check(&self, quality: &Quality, rules: &Rules) -> Result<(), Refusal> {
        if quality.samples < rules.min_samples {
            return Err(Refusal::TooFewSamples {
                have: quality.samples,
                need: rules.min_samples,
            });
        }
        if quality.octants != 0xff {
            return Err(Refusal::MissedDirections(!quality.octants));
        }
        if quality.spread.is_nan() || quality.spread > rules.max_spread {
            return Err(Refusal::Spread {
                spread: quality.spread,
                max: rules.max_spread,
            });
        }
        let ratio = self.axes_ut[2] / self.axes_ut[0];
        if ratio.is_nan() || ratio > rules.max_axis_ratio {
            return Err(Refusal::SoftIron {
                ratio,
                max: rules.max_axis_ratio,
            });
        }
        Ok(())
    }

    /// The fit as the orientation driver's settings: name and value.
    #[must_use]
    pub fn settings(&self) -> [(&'static str, f64); 9] {
        let o = self.offset_ut;
        let s = &self.soft_iron;
        [
            ("mag_bias_x_ut", o[0]),
            ("mag_bias_y_ut", o[1]),
            ("mag_bias_z_ut", o[2]),
            ("mag_soft_iron_xx", s[0][0]),
            ("mag_soft_iron_yy", s[1][1]),
            ("mag_soft_iron_zz", s[2][2]),
            ("mag_soft_iron_xy", s[0][1]),
            ("mag_soft_iron_xz", s[0][2]),
            ("mag_soft_iron_yz", s[1][2]),
        ]
    }
}

/// How a fit holds over its capture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality {
    /// The samples judged.
    pub samples: u32,
    /// The corrected samples' mean distance from zero, in µT.
    pub radius_ut: f64,
    /// Their standard deviation over that mean.
    pub spread: f64,
    /// Bit `n` set when a corrected sample pointed into octant `n`: bit 0 for x, 1 for y, 2 for z
    /// negative.
    pub octants: u8,
}

/// What a fit must meet to be used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rules {
    /// At least this many samples.
    pub min_samples: u32,
    /// The corrected radius's spread at most this (0.05 is 5%).
    pub max_spread: f64,
    /// The longest semi-axis at most this many times the shortest.
    pub max_axis_ratio: f64,
}

impl Default for Rules {
    /// 300 samples (half a minute of a 10 Hz chip), 5% spread, axes within 1.5 of each other.
    fn default() -> Self {
        Self {
            min_samples: 300,
            max_spread: 0.05,
            max_axis_ratio: 1.5,
        }
    }
}

/// Why a fit is not used.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal {
    /// Too few samples.
    TooFewSamples { have: u32, need: u32 },
    /// The field never pointed into these octants (bit `n` as in [`Quality::octants`]): the
    /// board was not turned through every orientation.
    MissedDirections(u8),
    /// The corrected samples are not on a sphere: something moved the field while turning.
    Spread { spread: f64, max: f64 },
    /// A soft iron stronger than any board's: most likely the capture, not the board.
    SoftIron { ratio: f64, max: f64 },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooFewSamples { have, need } => {
                write!(
                    f,
                    "{have} samples, {need} needed: turn the board for longer"
                )
            }
            Self::MissedDirections(bits) => {
                f.write_str("the field never pointed")?;
                let mut first = true;
                for n in 0..8 {
                    if bits & (1 << n) != 0 {
                        let s = |b: u8, axis| if n & b != 0 { ['-', axis] } else { ['+', axis] };
                        let [a, b, c] = [s(1, 'x'), s(2, 'y'), s(4, 'z')];
                        write!(
                            f,
                            "{}{}{}{}{}{}{}",
                            if first { " " } else { ", " },
                            a[0],
                            a[1],
                            b[0],
                            b[1],
                            c[0],
                            c[1]
                        )?;
                        first = false;
                    }
                }
                f.write_str(": turn the board through every orientation")
            }
            Self::Spread { spread, max } => write!(
                f,
                "the corrected field spreads {:.1}% (at most {:.1}%): keep the board away from iron, \
                 magnets and other electronics while turning it",
                spread * 100.0,
                max * 100.0
            ),
            Self::SoftIron { ratio, max } => write!(
                f,
                "the ellipsoid's axes differ by {ratio:.2} times (at most {max:.2}): capture again"
            ),
        }
    }
}

impl core::error::Error for Refusal {}
