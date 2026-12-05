//! Linux uAPI structures and safe wrappers over the system calls Lemnos needs: i2c-dev, spidev,
//! GPIO uAPI v2, netlink uevents, routing-socket link queries, inotify, poll, signalfd, dma-heap,
//! dma-buf, mappings, V4L2, the media controller, descriptor passing, eventfd, native AIO and
//! FunctionFS.
//!
//! One of the few crates allowed `unsafe`. Every block states why it is sound in a `SAFETY`
//! comment, and everything public here is safe to call. Chip-specific layouts arrive with the
//! crates that need them.

#![cfg(target_os = "linux")]

pub mod aio;
pub mod blockdev;
pub mod confined;
pub mod descriptor;
pub mod dir;
pub mod dma_buf;
pub mod dma_heap;
pub mod eventfd;
pub mod ext4;
pub mod functionfs;
pub mod gpio;
pub mod guest;
pub mod i2c;
pub mod inotify;
pub mod listen;
pub mod media;
pub mod mount;
// Its table macros and checked requests serve uAPI layouts that arrive with later crates.
#[allow(dead_code, unused_imports, unused_macros)]
mod ioctl;
pub mod mmap;
pub mod module;
pub mod netlink;
pub mod poll;
pub mod pool;
pub mod privilege;
pub mod process;
pub mod rootfs;
pub mod rp1_pio;
pub mod rtnetlink;
pub mod sandbox;
pub mod scm;
pub mod seccomp;
pub mod serial;
pub mod signal;
pub mod spi;
pub mod statfs;
pub mod stderr;
pub mod stream;
pub mod tcp;
pub mod time;
pub mod ubi;
pub mod udmabuf;
pub mod unix;
pub mod usbfs;
pub mod user;
pub mod v4l2;

pub use ioctl::{Ioctl, Pod, from_bytes, ioc, ior, iow, iowr, zeroed};

#[cfg(any(test, feature = "alloc-count"))]
pub mod test_alloc;
#[cfg(any(test, feature = "test-csi2"))]
pub mod test_csi2;
#[cfg(any(test, feature = "test-hold"))]
pub mod test_hold;
#[cfg(any(test, feature = "test-pty"))]
pub mod test_pty;
