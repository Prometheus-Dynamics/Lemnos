//! The `voltage/1` contract: a single voltage rail reading in volts.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_core::{Result, contract};

#[contract("voltage", version = 1, kind = "power")]
pub trait Voltage {
    /// Rail voltage in volts.
    #[method(1, reading = number)]
    #[reads]
    fn read(&mut self) -> Result<f32>;
}
