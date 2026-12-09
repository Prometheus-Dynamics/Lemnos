//! The USB Edge TPU accelerator as `npu/1`.
//!
//! The caller frames its program ([`program`]; an Edge TPU model's custom-op options are framed
//! by `lemnos-coral-edgetpu-frame`, `no_std`, which also holds the layout); the driver checks every range in it and sends
//! the chip the transfers its steps name, over the device's bulk endpoints ([`chip`]). It never
//! reads what the program means. No vendor library is linked or loaded: the register and
//! transfer facts are transcribed from libedgetpu's open-source user-space driver
//! (google-coral/libedgetpu, Apache-2.0, commit `e35aed18`), with each one's file named where
//! it is used.
//!
//! The device first comes up as its boot ROM and takes its firmware from `coral-loader`.
//!
//! Ran on a board on 2026-12-09: the firmware load, the bring-up and a MobileNet inference with
//! its known answer (`testing/board-runs/CORAL-EDGETPU.md`).

#![cfg(target_os = "linux")]
#![forbid(unsafe_code)]

pub mod chip;
pub mod driver;
pub mod program;
pub mod session;

pub use driver::{CoralEdgeTpu, CoralEdgeTpuNeeds, JOB_STREAM};

#[cfg(test)]
mod chip_tests;
#[cfg(test)]
mod tests;
