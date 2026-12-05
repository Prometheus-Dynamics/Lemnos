//! `lemnos-module-check look <node>`: the module's `LEMNOS_IOC_LOOK` against the fixture's two look
//! devices (testing/qemu/test_block/block_look.rs), which the module does not own. Each window
//! holds word i = `WORD | i`, and its last word, the guard, reads `GUARD`.
//!
//! Checks: the listed words come back in order; a guard bit that is clear lets the look read, one that
//! is set refuses it and leaves the list as it was; an offset out of the resource, unaligned, or past
//! the end with overflow is refused, and so is a guard out of the resource; a device that is not there
//! and a resource it lacks; a device held runtime-active is read, its usage reference given back (it
//! can suspend after), and a suspended one is refused; a caller without `CAP_SYS_RAWIO` is refused.

use std::io::{self, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::time::{Duration, Instant};

use lemnos_linux_sys::module::{self, LookGuard};
use lemnos_linux_sys::privilege;

const LOOK: &str = "lemnos-test-look";
const LOOK_PM: &str = "lemnos-test-look-pm";
/// block_look.rs's LOOK_WORD and LOOK_GUARD.
const WORD: u32 = 0x4c4b_0000;
const GUARD: u32 = 0x2;
/// The guard's offset: the last word of the 4K window.
const GUARD_AT: u32 = 0xffc;

struct Report {
    failures: u32,
}

impl Report {
    fn check(&mut self, ok: bool, what: &str) {
        let _ = writeln!(io::stdout(), "{} {what}", if ok { "ok  " } else { "FAIL" });
        if !ok {
            self.failures += 1;
        }
    }
}

fn errno(result: io::Result<()>) -> Option<i32> {
    result.err().and_then(|e| e.raw_os_error())
}

/// The device's runtime PM status, as its `power/runtime_status` says it.
fn status(device: &str) -> String {
    std::fs::read_to_string(format!(
        "/sys/bus/platform/devices/{device}/power/runtime_status"
    ))
    .map(|s| s.trim().to_string())
    .unwrap_or_default()
}

/// Writes `how` (`on` or `auto`) to the device's `power/control` and waits up to 2 s for `want`.
fn control(device: &str, how: &str, want: &str) -> bool {
    let at = format!("/sys/bus/platform/devices/{device}/power/control");
    if std::fs::write(&at, how).is_err() {
        return false;
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(2) {
        if status(device) == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Whether a child that has dropped to another user, with no capabilities, is refused with EPERM.
/// Forked before any thread starts: the check runs this first.
fn refused_without_rawio(node: BorrowedFd<'_>) -> bool {
    let Ok(pid) = privilege::fork() else {
        return false;
    };
    if pid == 0 {
        let plan = privilege::Plan {
            uid: 65534,
            gid: 65534,
            groups: Vec::new(),
            keep: Vec::new(),
        };
        let code = match privilege::drop_to(&plan) {
            Err(_) => 3,
            Ok(()) => match errno(module::look(node, LOOK, 0, None, &mut [0])) {
                Some(libc::EPERM) => 0,
                _ => 1,
            },
        };
        std::process::exit(code);
    }
    matches!(privilege::wait_child(pid), Ok(privilege::ChildEnd::Exit(0)))
}

pub fn run(node: &str) -> u32 {
    let mut report = Report { failures: 0 };
    let fd = match module::open_shared(Path::new(node)) {
        Ok(fd) => fd,
        Err(e) => {
            report.check(false, &format!("{node} opened: {e}"));
            return report.failures;
        }
    };
    let node = fd.as_fd();
    report.check(
        refused_without_rawio(node),
        "look: a caller without CAP_SYS_RAWIO is refused with EPERM",
    );

    let mut regs = [0, 4, 0x40, 0xff8];
    let read = module::look(node, LOOK, 0, None, &mut regs);
    report.check(
        read.is_ok() && regs == [WORD, WORD | 1, WORD | 0x10, WORD | 0x3fe],
        &format!("look: the listed words, in order ({read:?}, {regs:x?})"),
    );
    let mut regs = [0xff8, 0];
    report.check(
        module::look(node, LOOK, 0, None, &mut regs).is_ok() && regs == [WORD | 0x3fe, WORD],
        "look: the order is the list's, not the offsets'",
    );
    let mut regs = [GUARD_AT];
    report.check(
        module::look(node, LOOK, 0, None, &mut regs).is_ok() && regs == [GUARD],
        "look: the guard word reads as the fixture wrote it",
    );

    let clear = Some(LookGuard {
        offset: GUARD_AT,
        mask: 0x1,
    });
    let set = Some(LookGuard {
        offset: GUARD_AT,
        mask: 0x2,
    });
    let mut regs = [4];
    report.check(
        module::look(node, LOOK, 0, clear, &mut regs).is_ok() && regs == [WORD | 1],
        "look: a guard bit that is clear lets it read",
    );
    let mut regs = [4];
    report.check(
        errno(module::look(node, LOOK, 0, set, &mut regs)) == Some(libc::EAGAIN) && regs == [4],
        "look: a guard bit that is set refuses it with EAGAIN, the list left as it was",
    );

    for (offsets, what) in [
        (&[2u32][..], "an unaligned offset"),
        (&[0x1000], "an offset past the resource"),
        (&[0xffc, 0xffff_fffc], "an offset whose end overflows"),
    ] {
        let mut regs = offsets.to_vec();
        report.check(
            errno(module::look(node, LOOK, 0, None, &mut regs)) == Some(libc::EINVAL),
            &format!("look: {what} is refused with EINVAL"),
        );
    }
    let outside = Some(LookGuard {
        offset: 0x1000,
        mask: 1,
    });
    report.check(
        errno(module::look(node, LOOK, 0, outside, &mut [0])) == Some(libc::EINVAL),
        "look: a guard past the resource is refused with EINVAL",
    );
    report.check(
        errno(module::look(node, "lemnos-test-nothing", 0, None, &mut [0])) == Some(libc::ENODEV),
        "look: a device that is not there is refused with ENODEV",
    );
    report.check(
        errno(module::look(node, LOOK, 1, None, &mut [0])) == Some(libc::ENXIO),
        "look: a resource the device lacks is refused with ENXIO",
    );

    report.check(
        status(LOOK_PM) == "active",
        "look: the PM device starts held active",
    );
    let mut ok = true;
    for _ in 0..20 {
        let mut regs = [8];
        ok &= module::look(node, LOOK_PM, 0, None, &mut regs).is_ok() && regs == [WORD | 2];
    }
    report.check(ok, "look: a device held runtime-active is read, 20 times");
    report.check(
        control(LOOK_PM, "auto", "suspended"),
        "look: it suspends once let go: no usage reference was left behind",
    );
    let mut regs = [8];
    report.check(
        errno(module::look(node, LOOK_PM, 0, None, &mut regs)) == Some(libc::EAGAIN) && regs == [8],
        "look: a runtime-suspended device is refused with EAGAIN, the list left as it was",
    );
    report.check(
        control(LOOK_PM, "on", "active"),
        "look: the PM device woken again",
    );
    let mut regs = [8];
    report.check(
        module::look(node, LOOK_PM, 0, None, &mut regs).is_ok() && regs == [WORD | 2],
        "look: and read again",
    );
    let _ = writeln!(
        io::stdout(),
        "lemnos-module-check look: {} failed",
        report.failures
    );
    report.failures
}
