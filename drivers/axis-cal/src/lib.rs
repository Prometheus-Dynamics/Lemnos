//! A three-axis sensor's calibration: what an accelerometer, gyroscope or magnetometer driver
//! applies to each sample before anyone sees it.
//!
//! The reading is `M (raw − offset)`: the offset in the reading's own unit (m/s², rad/s or
//! tesla, as the contract says) and `M` a 3×3 matrix. The twelve values are settings of the
//! sensor's device, named for the sensor so one device can hold two ([`Sensor::keys`]):
//! `accel_cal_offset_x`, `_y`, `_z`, then `accel_cal_matrix_xx`, `_xy`, `_xz`, `_yx`, ... `_zz`,
//! row by row; `gyro_cal_*` and `mag_cal_*` the same. A fit (`lemnos-imu-fit`) prints them; a
//! unit's settings file keeps them (`docs/boards.md`, "Unit settings").
//!
//! A sensor with none of its twelve is uncalibrated and its readings are its raw ones. It takes
//! all twelve or none: some but not all is refused by the first missing, as is a value that is
//! not a finite number or a matrix whose determinant is outside 0.5 to 2 (a fit's is near 1, and
//! `M` must have an inverse so the raw sample can be had back: [`Correction::raw_of`]).
//!
//! The same code runs in Lemnos's drivers and in a microcontroller's firmware: no_std, no
//! allocation, no dependencies.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;

/// Which sensor a calibration is for: it names the twelve settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensor {
    /// An accelerometer: m/s².
    Accel,
    /// A gyroscope: rad/s.
    Gyro,
    /// A magnetometer: tesla.
    Mag,
}

macro_rules! keys {
    ($p:literal) => {
        [
            concat!($p, "_cal_offset_x"),
            concat!($p, "_cal_offset_y"),
            concat!($p, "_cal_offset_z"),
            concat!($p, "_cal_matrix_xx"),
            concat!($p, "_cal_matrix_xy"),
            concat!($p, "_cal_matrix_xz"),
            concat!($p, "_cal_matrix_yx"),
            concat!($p, "_cal_matrix_yy"),
            concat!($p, "_cal_matrix_yz"),
            concat!($p, "_cal_matrix_zx"),
            concat!($p, "_cal_matrix_zy"),
            concat!($p, "_cal_matrix_zz"),
        ]
    };
}

/// An accelerometer's twelve settings: the offset's three, then the matrix's nine row by row.
pub const ACCEL_KEYS: [&str; 12] = keys!("accel");
/// A gyroscope's twelve settings.
pub const GYRO_KEYS: [&str; 12] = keys!("gyro");
/// A magnetometer's twelve settings.
pub const MAG_KEYS: [&str; 12] = keys!("mag");

impl Sensor {
    /// Its twelve settings, in the order [`Correction::values`] gives them.
    pub const fn keys(self) -> &'static [&'static str; 12] {
        match self {
            Self::Accel => &ACCEL_KEYS,
            Self::Gyro => &GYRO_KEYS,
            Self::Mag => &MAG_KEYS,
        }
    }

    /// The word its settings start with: `accel`, `gyro` or `mag`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Accel => "accel",
            Self::Gyro => "gyro",
            Self::Mag => "mag",
        }
    }
}

/// The smallest and largest determinant `M` may have.
pub const DETERMINANT: (f64, f64) = (0.5, 2.0);

/// The id of no calibration: what an uncalibrated device answers.
pub const UNCALIBRATED: u32 = 0;

/// A calibration: the offset taken off each sample, then the matrix it is multiplied by.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Correction {
    sensor: Sensor,
    offset: [f32; 3],
    matrix: [[f32; 3]; 3],
}

/// Why twelve values are not a calibration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invalid {
    /// Some of a sensor's twelve are set but not this one.
    Missing(&'static str),
    /// This one is not a finite number.
    NotFinite(&'static str),
    /// The sensor's matrix has a determinant outside [`DETERMINANT`].
    Determinant(Sensor),
}

impl Invalid {
    /// The setting it is about.
    pub const fn key(self) -> &'static str {
        match self {
            Self::Missing(key) | Self::NotFinite(key) => key,
            Self::Determinant(sensor) => sensor.keys()[3],
        }
    }

    /// A stable code, for a log or a test.
    pub const fn code(self) -> &'static str {
        match self {
            Self::Missing(_) => "missing",
            Self::NotFinite(_) => "not_finite",
            Self::Determinant(_) => "determinant",
        }
    }

    /// Words for a person.
    pub const fn words(self) -> &'static str {
        match self {
            Self::Missing(_) => {
                "a calibration sets all twelve of its sensor's cal_offset_* and cal_matrix_*, or none"
            }
            Self::NotFinite(_) => "must be a finite number",
            Self::Determinant(_) => "the calibration matrix's determinant must be from 0.5 to 2",
        }
    }
}

impl core::fmt::Display for Invalid {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}: {}", self.key(), self.words())
    }
}

impl core::error::Error for Invalid {}

impl Correction {
    /// No change: the raw sample is the reading.
    pub const fn identity(sensor: Sensor) -> Self {
        Self {
            sensor,
            offset: [0.0; 3],
            matrix: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        }
    }

    /// A calibration from its offset and matrix, checked as the settings are.
    pub fn new(sensor: Sensor, offset: [f64; 3], matrix: [[f64; 3]; 3]) -> Result<Self, Invalid> {
        let [o, [a, b, c], [d, e, f], [g, h, i]] = [offset, matrix[0], matrix[1], matrix[2]];
        Self::from_values(sensor, [o[0], o[1], o[2], a, b, c, d, e, f, g, h, i])
    }

    /// The calibration of `sensor` the settings give: `get` answers each of its
    /// [`Sensor::keys`] by name. `Ok(None)` when none of them is set.
    pub fn from_settings(
        sensor: Sensor,
        mut get: impl FnMut(&'static str) -> Option<f64>,
    ) -> Result<Option<Self>, Invalid> {
        let mut values = [0.0; 12];
        let mut set = 0;
        let mut missing = None;
        for (key, value) in sensor.keys().iter().zip(values.iter_mut()) {
            match get(key) {
                Some(v) => {
                    *value = v;
                    set += 1;
                }
                None => missing = missing.or(Some(*key)),
            }
        }
        match (set, missing) {
            (0, _) => Ok(None),
            (_, Some(key)) => Err(Invalid::Missing(key)),
            (_, None) => Self::from_values(sensor, values).map(Some),
        }
    }

    fn from_values(sensor: Sensor, values: [f64; 12]) -> Result<Self, Invalid> {
        if let Some((key, _)) = sensor
            .keys()
            .iter()
            .zip(values)
            .find(|(_, v)| !v.is_finite())
        {
            return Err(Invalid::NotFinite(key));
        }
        let m = [
            [values[3], values[4], values[5]],
            [values[6], values[7], values[8]],
            [values[9], values[10], values[11]],
        ];
        let det = determinant(&m);
        if !(DETERMINANT.0..=DETERMINANT.1).contains(&det) {
            return Err(Invalid::Determinant(sensor));
        }
        // The values are kept as the drivers use them; f32 holds a sensor's figures to well
        // under one step.
        #[allow(clippy::cast_possible_truncation)]
        let f = |v: f64| v as f32;
        Ok(Self {
            sensor,
            offset: [f(values[0]), f(values[1]), f(values[2])],
            matrix: m.map(|row| row.map(f)),
        })
    }

    /// The reading for a raw sample: `M (raw − offset)`.
    #[inline]
    pub fn apply(&self, raw: [f32; 3]) -> [f32; 3] {
        let d = [
            raw[0] - self.offset[0],
            raw[1] - self.offset[1],
            raw[2] - self.offset[2],
        ];
        let m = &self.matrix;
        [
            m[0][0] * d[0] + m[0][1] * d[1] + m[0][2] * d[2],
            m[1][0] * d[0] + m[1][1] * d[1] + m[1][2] * d[2],
            m[2][0] * d[0] + m[2][1] * d[1] + m[2][2] * d[2],
        ]
    }

    /// The raw sample a reading came from: `M⁻¹ reading + offset`, worked in f64. Exact to the
    /// rounding of an f32, far below one step of a sensor.
    pub fn raw_of(&self, reading: [f32; 3]) -> [f32; 3] {
        let m = self.matrix.map(|row| row.map(f64::from));
        let det = determinant(&m);
        // The adjugate over the determinant; every way to make one keeps det in 0.5..=2.
        let inv = [
            [
                (m[1][1] * m[2][2] - m[1][2] * m[2][1]) / det,
                (m[0][2] * m[2][1] - m[0][1] * m[2][2]) / det,
                (m[0][1] * m[1][2] - m[0][2] * m[1][1]) / det,
            ],
            [
                (m[1][2] * m[2][0] - m[1][0] * m[2][2]) / det,
                (m[0][0] * m[2][2] - m[0][2] * m[2][0]) / det,
                (m[0][2] * m[1][0] - m[0][0] * m[1][2]) / det,
            ],
            [
                (m[1][0] * m[2][1] - m[1][1] * m[2][0]) / det,
                (m[0][1] * m[2][0] - m[0][0] * m[2][1]) / det,
                (m[0][0] * m[1][1] - m[0][1] * m[1][0]) / det,
            ],
        ];
        let r = reading.map(f64::from);
        #[allow(clippy::cast_possible_truncation)]
        let row = |i: usize| {
            (inv[i][0] * r[0] + inv[i][1] * r[1] + inv[i][2] * r[2] + f64::from(self.offset[i]))
                as f32
        };
        [row(0), row(1), row(2)]
    }

    /// The calibration's id: a 32-bit FNV-1a hash of its twelve values as stored (f32, little
    /// endian, offset then matrix by rows), never 0. A device answers it so a reader knows which
    /// calibration its samples went through: the same values give the same id on every board and
    /// across restarts, and an uncalibrated device answers [`UNCALIBRATED`]. The sensor is not
    /// in it: a device answers each sensor's on that sensor's contract.
    pub fn id(&self) -> u32 {
        let mut hash: u32 = 0x811c_9dc5;
        for v in self.flat() {
            for byte in v.to_bits().to_le_bytes() {
                hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
            }
        }
        not_uncalibrated(hash)
    }

    /// Which sensor it is for.
    pub const fn sensor(&self) -> Sensor {
        self.sensor
    }

    /// The offset taken off each sample.
    pub const fn offset(&self) -> [f32; 3] {
        self.offset
    }

    /// The matrix, row by row.
    pub const fn matrix(&self) -> [[f32; 3]; 3] {
        self.matrix
    }

    /// The twelve settings, named as in [`Sensor::keys`].
    pub fn values(&self) -> [(&'static str, f64); 12] {
        let mut out = [("", 0.0); 12];
        for ((slot, key), v) in out.iter_mut().zip(self.sensor.keys()).zip(self.flat()) {
            *slot = (key, f64::from(v));
        }
        out
    }

    fn flat(&self) -> [f32; 12] {
        let o = self.offset;
        let m = self.matrix;
        [
            o[0], o[1], o[2], m[0][0], m[0][1], m[0][2], m[1][0], m[1][1], m[1][2], m[2][0],
            m[2][1], m[2][2],
        ]
    }
}

/// The id of an optional calibration: [`UNCALIBRATED`] for none.
pub fn id_of(correction: Option<&Correction>) -> u32 {
    correction.map_or(UNCALIBRATED, Correction::id)
}

/// A hash as an id: 0 means uncalibrated, so a hash of 0 is given as 1.
const fn not_uncalibrated(hash: u32) -> u32 {
    if hash == UNCALIBRATED { 1 } else { hash }
}

/// Applies an optional calibration: `None` is the raw sample, for one branch.
#[inline]
pub fn apply(correction: Option<&Correction>, raw: [f32; 3]) -> [f32; 3] {
    match correction {
        Some(c) => c.apply(raw),
        None => raw,
    }
}

fn determinant(m: &[[f64; 3]; 3]) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}
