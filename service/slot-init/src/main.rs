//! `lemnos-slot-init`: the `/init` of a slot's initramfs. It finds the data partition, opens the
//! slot's EROFS image through dm-verity with the root hash on the kernel command line, and
//! `switch_root`s into it; when the slot can't come up it falls back (see [`decide`]). The
//! layout and the boot records are `lemnos-slot-store`'s, shared with the `system-slots` driver.
//!
//! Built static for the initramfs: `docs/slots.md` has the build and what goes beside it.

use lemnos_shipped_features as _;

mod boot;
mod cmdline;
mod decide;
mod dog;
mod kernel;
mod machine_id;
mod ops;
mod partition;
mod root_check;
mod sys;

use std::time::Duration;

use ops::Ops;

/// The version line: the package version and the Lemnos source commit this binary was built from.
const VERSION_LINE: &str = env!("LEMNOS_VERSION_LINE");

fn main() {
    let system = sys::System::new();
    // The first log line: which Lemnos source this initramfs was built from.
    system.log(VERSION_LINE);
    let env = boot::Env::board();
    let why = boot::boot(&system, &env);
    // boot returns only when a restart was asked for and did not happen, or when the slot could not
    // start. The watchdog is not fed from here on, so a loop in this final stage resets the board.
    system.stop_feeding();
    // PID 1 never exits: the kernel would panic. Keep asking for a restart.
    loop {
        system.log(&format!(
            "slot-init: still here after a restart was asked for: {why}"
        ));
        system.sleep(Duration::from_secs(5));
        system.restart(None);
    }
}
