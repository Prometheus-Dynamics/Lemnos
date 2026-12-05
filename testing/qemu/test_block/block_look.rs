// SPDX-License-Identifier: GPL-2.0
//! Two devices for the module's LEMNOS_IOC_LOOK, which reads registers of a device the module does
//! not own. Made by init when `look_phys` names 8K of the memory the guest set aside (memmap=), since
//! the look maps with ioremap, which refuses ordinary RAM.
//!
//! - `lemnos-test-look`: one 4K memory resource; runtime PM never enabled, so the look reads it as a
//!   device whose driver does not use runtime PM.
//! - `lemnos-test-look-pm`: the next 4K; runtime PM enabled, and held active (pm_runtime_forbid). Its
//!   PM domain's runtime suspend and resume do nothing and succeed. (pm_runtime_no_callbacks would do
//!   as much, but it takes away the device's `power/control` and `power/runtime_status`.) The check suspends it by writing `auto` to its `power/control`, and wakes it
//!   with `on`.
//!
//! Each window holds word i = LOOK_WORD | i, except its last word, LOOK_GUARD: a guard register with
//! bit 1 set and bit 0 clear.

use core::{
    ptr,
    sync::atomic::{AtomicPtr, Ordering},
};

use super::fixture::res_mem;
use super::{device_info, wr, SZ_4K};
use kernel::{
    bindings,
    error::from_err_ptr,
    ffi::{c_int, c_ulong},
    prelude::*,
};

/// Word i of each window, but the last.
pub(crate) const LOOK_WORD: u32 = 0x4c4b_0000;
/// The last word of each window.
pub(crate) const LOOK_GUARD: u32 = 0x2;

static LOOK: AtomicPtr<bindings::platform_device> = AtomicPtr::new(ptr::null_mut());
static LOOK_PM: AtomicPtr<bindings::platform_device> = AtomicPtr::new(ptr::null_mut());

/// The PM domain of `lemnos-test-look-pm`: runtime suspend and resume that succeed, nothing else.
struct Domain(bindings::dev_pm_domain);
// SAFETY: never written after it is built; the PM core only reads it.
unsafe impl Sync for Domain {}

/// A runtime suspend or resume with nothing to do.
unsafe extern "C" fn nothing(_dev: *mut bindings::device) -> c_int {
    0
}

static DOMAIN: Domain = Domain({
    // SAFETY: dev_pm_domain is callbacks and plain words, for which zero is "none".
    let mut domain: bindings::dev_pm_domain = unsafe { core::mem::zeroed() };
    domain.ops.runtime_suspend = Some(nothing);
    domain.ops.runtime_resume = Some(nothing);
    domain
});

/// Fills the window at `at` with its words.
fn fill(at: u64) -> Result {
    // SAFETY: a page of the memory the guest set aside (memmap=), mapped uncached as ioremap does.
    let regs = unsafe { bindings::ioremap(at, SZ_4K as c_ulong) }.cast::<u8>();
    if regs.is_null() {
        return Err(ENOMEM);
    }
    for i in 0..SZ_4K / 4 {
        let word = if i == SZ_4K / 4 - 1 { LOOK_GUARD } else { LOOK_WORD | i as u32 };
        // SAFETY: word i of the page just mapped.
        unsafe { wr(regs, i * 4, word) };
    }
    // SAFETY: the mapping made above, unmapped once.
    unsafe { bindings::iounmap(regs.cast()) };
    Ok(())
}

/// Registers a device named `name` with the one 4K memory resource at `at`.
fn register(name: &'static CStr, at: u64) -> Result<*mut bindings::platform_device> {
    fill(at)?;
    let res = [res_mem(at, SZ_4K as u64)];
    let info = device_info(name, res.as_ptr(), res.len(), ptr::null());
    // SAFETY: the information and its resource live for the call, which copies them.
    from_err_ptr(unsafe { bindings::platform_device_register_full(&raw const info) })
}

/// Makes both devices over the 8K at `phys`.
pub(crate) fn setup(phys: u64) -> Result {
    LOOK.store(register(c"lemnos-test-look", phys)?, Ordering::Relaxed);
    let pm = register(c"lemnos-test-look-pm", phys + SZ_4K as u64)?;
    LOOK_PM.store(pm, Ordering::Relaxed);
    // SAFETY: the device is registered: its `dev`.
    let dev = unsafe { &raw mut (*pm).dev };
    // SAFETY: a registered device with no driver and no domain, before its runtime PM is enabled;
    // the domain is static and only read.
    unsafe { (*dev).pm_domain = (&raw const DOMAIN.0).cast_mut() };
    // SAFETY: as above: enabled, still suspended, its status since registration.
    unsafe { bindings::pm_runtime_enable(dev) };
    // SAFETY: as above: held active until the check writes `auto` to power/control.
    unsafe { bindings::pm_runtime_forbid(dev) };
    Ok(())
}

pub(crate) fn teardown() {
    for slot in [&LOOK_PM, &LOOK] {
        let pdev = slot.swap(ptr::null_mut(), Ordering::Relaxed);
        if !pdev.is_null() {
            // SAFETY: the device was registered by setup, and this is its one unregistration. Its
            // domain is static, so it may stay set.
            unsafe { bindings::platform_device_unregister(pdev) };
        }
    }
}
