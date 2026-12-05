// SPDX-License-Identifier: GPL-2.0
//! LEMNOS_IOC_LOOK: a read of listed registers of a platform device the module need not own, for the
//! daemon's records (lemnos.h, struct lemnos_look). The daemon uses it to save what a controller a stock
//! driver drives showed at the moment its stall watch fired.
//!
//! It only reads. The device is found by name on the platform bus, its memory resource is mapped
//! uncached for the call alone (plain ioremap: the resource is the stock driver's, so it is not
//! requested), each listed offset is read with readl, and the mapping is dropped. Every offset is
//! checked against the resource's size before anything is mapped, with arithmetic that cannot
//! overflow. A device that is runtime-suspended is not touched; the reference taken to keep it
//! awake for the reads is given back after them. A device whose driver does not use runtime PM
//! (`pm_runtime_get_if_active` says EINVAL) is read: nothing in the PM core suspends it. The guard
//! register, when the caller names one, is read first, and a set bit of its mask refuses the rest: it
//! is how the caller says "a clock this device's own driver gates is off".

use crate::bindings as lb;
use core::{ffi::c_void, mem::offset_of, ptr};
use kernel::{
    bindings,
    error::{code::*, Error},
    ffi::{c_char, c_int, c_long, c_ulong},
    prelude::*,
    uaccess::{UserPtr, UserSlice},
};

/// LEMNOS_LOOK_MAX of lemnos.h.
const MAX: usize = lb::LEMNOS_LOOK_MAX as usize;
/// rpm_flags of pm.h: the put that pairs with the get, and the asynchronous idle.
const RPM_GET_PUT: c_int = bindings::RPM_GET_PUT as c_int;
const RPM_ASYNC: c_int = bindings::RPM_ASYNC as c_int;

const _: () = assert!(core::mem::size_of::<lb::lemnos_look>() == 72);

unsafe extern "C" {
    /// lemnos_helpers.c: bus_find_device_by_name, an inline (as rs/pwm.rs declares it).
    fn lemnos_bus_find_device_by_name(bus: *const c_void, name: *const c_char) -> *mut c_void;
    /// The bus the platform devices are on: an exported data symbol.
    static platform_bus_type: [u8; 0];
}

/// `LEMNOS_IOC_LOOK`.
///
/// # Safety
/// `l` is the ioctl's argument, from the copy.
pub(crate) unsafe extern "C" fn lem_look(l: *const lb::lemnos_look) -> c_long {
    // SAFETY: the caller's argument.
    match look(unsafe { &*l }) {
        Ok(()) => 0,
        Err(e) => e.to_errno() as c_long,
    }
}

/// Whether `offset` names a whole 32-bit register inside a resource of `size` bytes.
fn inside(offset: u32, size: u64) -> bool {
    offset % 4 == 0 && u64::from(offset).checked_add(4).is_some_and(|end| end <= size)
}

fn look(l: &lb::lemnos_look) -> Result {
    // SAFETY: capable() reads the current task's credentials.
    if !unsafe { bindings::capable(bindings::CAP_SYS_RAWIO as c_int) } {
        return Err(EPERM);
    }
    let count = l.count as usize;
    if count == 0 || count > MAX {
        return Err(EINVAL);
    }
    // The name, NUL-terminated inside its field, and not empty.
    let name = &l.device;
    let len = name.iter().position(|&b| b == 0).ok_or(EINVAL)?;
    if len == 0 {
        return Err(EINVAL);
    }
    let mut regs = [0u32; MAX];
    let list = &mut regs[..count];
    UserSlice::new(UserPtr::from_addr(l.regs as usize), count * 4)
        .reader()
        .read_slice(IntoBytes::as_mut_bytes(list))?;

    // SAFETY: `name` is NUL-terminated inside its field (checked above); the bus is the platform bus.
    let dev = unsafe {
        lemnos_bus_find_device_by_name(ptr::addr_of!(platform_bus_type).cast(), name.as_ptr())
    }
    .cast::<bindings::device>();
    if dev.is_null() {
        return Err(ENODEV);
    }
    let read = read_device(dev, l, list);
    // SAFETY: drops the reference bus_find_device_by_name took on `dev`.
    unsafe { bindings::put_device(dev) };
    read?;
    UserSlice::new(UserPtr::from_addr(l.regs as usize), count * 4)
        .writer()
        .write_slice(IntoBytes::as_bytes(list))
}

/// Checks the offsets against the resource, keeps the device awake, and reads. `dev` is referenced.
fn read_device(dev: *mut bindings::device, l: &lb::lemnos_look, list: &mut [u32]) -> Result {
    // SAFETY: `dev` is on the platform bus (it was found there), so it is the `dev` of a platform_device.
    let pdev = unsafe { dev.cast::<u8>().sub(offset_of!(bindings::platform_device, dev)) }
        .cast::<bindings::platform_device>();
    // SAFETY: `pdev` is the referenced device's container; the resource lives as long as the device.
    let res = unsafe { bindings::platform_get_resource(pdev, bindings::IORESOURCE_MEM, l.index) };
    if res.is_null() {
        return Err(ENXIO);
    }
    // SAFETY: as above: a resource of the referenced device.
    let (start, end) = unsafe { ((*res).start, (*res).end) };
    // resource_size(), an inline: end - start + 1, with a resource that ends before it starts refused.
    let size = end.checked_sub(start).and_then(|s| s.checked_add(1)).ok_or(EINVAL)?;
    let guarded = l.guard_mask != 0;
    if list.iter().any(|&off| !inside(off, size)) || (guarded && !inside(l.guard, size)) {
        return Err(EINVAL);
    }
    // The span the reads need, mapped alone.
    let guard = if guarded { l.guard } else { list[0] };
    let first = list.iter().fold(guard, |least, &off| least.min(off));
    let last = list.iter().fold(guard, |most, &off| most.max(off));
    let span = u64::from(last - first) + 4;

    // SAFETY: `dev` is referenced; the call takes a usage reference only when the device is active.
    // It answers 1 with the reference taken, 0 when not active, -EINVAL when runtime PM is disabled.
    let pm = unsafe { bindings::pm_runtime_get_if_active(dev) };
    let held = match pm {
        1 => true,
        0 => return Err(EAGAIN),
        e if e == -(bindings::EINVAL as c_int) => false,
        e => return Err(Error::from_errno(e)),
    };
    let read = map_and_read(start + u64::from(first), span, first, l, list);
    if held {
        // SAFETY: gives back the usage reference pm_runtime_get_if_active took above.
        unsafe { bindings::__pm_runtime_idle(dev, RPM_GET_PUT | RPM_ASYNC) };
    }
    read
}

/// Maps `span` bytes at physical `at` (the register at offset `first`), reads the guard and then the
/// list, and unmaps. Every offset was checked to lie inside the span.
fn map_and_read(at: u64, span: u64, first: u32, l: &lb::lemnos_look, list: &mut [u32]) -> Result {
    // SAFETY: a range inside a memory resource of a live device, mapped uncached for this call alone.
    let base = unsafe { bindings::ioremap(at, span as c_ulong) };
    if base.is_null() {
        return Err(ENOMEM);
    }
    let reg = |off: u32| -> u32 {
        // SAFETY: `off - first + 4 <= span`: each offset was checked inside the resource, and the span
        // runs from the least offset to the greatest; the read is one aligned word.
        unsafe { bindings::readl(base.cast::<u8>().add((off - first) as usize).cast()) }
    };
    let gated = l.guard_mask != 0 && reg(l.guard) & l.guard_mask != 0;
    if !gated {
        for slot in list.iter_mut() {
            *slot = reg(*slot);
        }
    }
    // SAFETY: the mapping made above, unmapped once.
    unsafe { bindings::iounmap(base) };
    if gated { Err(EAGAIN) } else { Ok(()) }
}
