//! The `magnetometer/1` contract.
//!
//! Readings are calibrated. A device with a stored calibration (twelve settings, `lemnos-axis-cal`)
//! answers `M (raw − offset)` in `read` and `read_stamped`; `calibration` says which calibration
//! that was, 0 for none.
//!
//! Compatibility. `read_stamped` (method 2) and `calibration` (method 3) are additions, after the
//! base method, so the base hash does not change. A consumer built before them never calls them. A
//! device without one answers `NOT_SUPPORTED`.

#![no_std]

use lemnos_core::{Decode, Encode, Result, Vector3, contract};

/// One sample and the time it was read, `at_ns` in the host's `now_ns`.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Default)]
pub struct Sample {
    pub at_ns: u64,
    pub value: Vector3,
}

#[contract("magnetometer", version = 1, kind = "sensor")]
pub trait Magnetometer {
    /// Magnetic field in tesla.
    #[method(1, reading = three_axes)]
    #[reads]
    #[samples]
    fn read(&mut self) -> Result<Vector3>;
    /// What `read` answers, with the host time it was read: the newest sample, stamped when the
    /// read took it.
    #[method(2)]
    #[reads]
    #[added]
    fn read_stamped(&mut self) -> Result<Sample>;
    /// The id of the calibration every reading goes through: `lemnos-axis-cal`'s `Correction::id`
    /// of the device's stored `cal_offset_*` and `cal_matrix_*`, or 0 when it has none and its
    /// readings are the raw ones.
    #[method(3)]
    #[reads]
    #[added]
    fn calibration(&mut self) -> Result<u32>;
}
