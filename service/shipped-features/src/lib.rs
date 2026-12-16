//! The feature baseline of the shipped programs. It has no code: its manifest (`Cargo.toml`) is the
//! point. Every shipped program depends on it, so each program requests the same features of the
//! crates they share, whether it is built alone or with the others.

use lemnos_driver_usb_gadget as _;
use lemnos_slot_store as _;
#[cfg(feature = "orion")]
use orion as _;
