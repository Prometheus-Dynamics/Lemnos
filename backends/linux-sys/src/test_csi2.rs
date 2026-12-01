//! The fake camera receiver of the QEMU harness's test module (`testing/qemu/test_block`, the
//! `/dev/lemnos-test-csi2` node): one request, which fires a status word the fake block acts on.
//! Test support only: a frame is a start (`FS`, which latches the buffer's address) and an end
//! (`FE_ACK`, which fills the latched buffer with the next pattern).

use std::io;
use std::os::fd::BorrowedFd;

use crate::ioctl::Ioctl;

/// `TCSI_FS`: a frame starts, latching the buffer address the block was given.
pub const FS: u32 = 0x1;
/// `TCSI_FE_ACK`: the frame ends; the latched buffer is filled.
pub const FE_ACK: u32 = 0x100;

/// `TCSI_IOC_FIRE`, `_IOW('T', 1, __u32)`.
const FIRE: Ioctl<u32> = Ioctl::new(crate::ioctl::iow::<u32>(b'T', 1), "TCSI_IOC_FIRE");

/// The fake receiver's image-channel registers, as `TCSI_IOC_PEEK` reads them. `addr0` is the
/// buffer address the channel latches at its next frame start; zero while no buffer is armed.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Regs {
    /// The low address bits the next frame start latches; zero while nothing is armed.
    pub addr0: u32,
    /// The high address bits.
    pub addr1: u32,
    /// The armed buffer's length, in 16-byte units.
    pub length: u32,
    /// The line stride.
    pub stride: u32,
    /// The channel's control word.
    pub ctrl: u32,
    /// The frame size: lines in the high half.
    pub frame_size: u32,
    /// Frames in the high half, lines in the low, each wrapping.
    pub debug: u32,
    /// Always zero.
    pub reserved: u32,
}

// SAFETY: plain integers, no padding: every bit pattern is a value.
unsafe impl crate::ioctl::Pod for Regs {}

/// `TCSI_IOC_PEEK`, `_IOR('T', 2, struct tcsi_regs)`.
const PEEK: Ioctl<Regs> = Ioctl::new(crate::ioctl::ior::<Regs>(b'T', 2), "TCSI_IOC_PEEK");

/// Reads the fake receiver's image-channel registers.
pub fn peek(fd: BorrowedFd<'_>) -> io::Result<Regs> {
    let mut regs = Regs::default();
    PEEK.call(fd, &mut regs)?;
    Ok(regs)
}

/// Fires `status` on the fake receiver's node, and returns once the request was taken.
pub fn fire(fd: BorrowedFd<'_>, mut status: u32) -> io::Result<()> {
    FIRE.call(fd, &mut status).map(|_| ())
}
