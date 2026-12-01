//! `lemnos-throttled`: the Raspberry Pi firmware's throttled state, read once, for a board run's
//! step markers.
//!
//! ```text
//! lemnos-throttled [--device PATH]
//! ```
//!
//! Reads tag `0x00030046` through the firmware mailbox (`/dev/vcio` by default, root only) with
//! the value 0, so the sticky bits are not cleared, and prints one line: the word as
//! `vcgencmd get_throttled` prints it, then each set bit by name, now and since boot
//! (`lemnos_driver_rpi_firmware_sys::Throttled::describe`), for example
//! `throttled=0x50005 under-voltage-now throttled-now under-voltage-occurred throttled-occurred`.
//! A failed read prints `throttled=unreadable (<error>)` and exits 1: a board run records that
//! as no reading, never as none.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use lemnos_driver_rpi_firmware_sys::{DEFAULT_DEVICE, Mailbox};

fn main() -> ExitCode {
    let mut device = PathBuf::from(DEFAULT_DEVICE);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match (arg.as_str(), args.next()) {
            ("--device", Some(path)) => device = PathBuf::from(path),
            _ => {
                let _ = writeln!(std::io::stderr(), "usage: lemnos-throttled [--device PATH]");
                return ExitCode::from(2);
            }
        }
    }
    match Mailbox::open(&device).and_then(|mailbox| mailbox.throttled()) {
        Ok(state) => {
            let _ = writeln!(std::io::stdout(), "throttled={}", state.describe());
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(
                std::io::stdout(),
                "throttled=unreadable ({}: {error})",
                device.display()
            );
            ExitCode::from(1)
        }
    }
}
