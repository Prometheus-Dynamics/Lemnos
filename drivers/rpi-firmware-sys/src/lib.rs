//! The Raspberry Pi firmware's property mailbox, on `/dev/vcio`, for the boot count, the reboot
//! order and the throttled state: the one place Lemnos touches the firmware.
//!
//! The firmware counts boots in an 8-bit register (`boot_count`, wrapping at 256) that is cleared
//! when power is removed. The OS reads it at `/proc/device-tree/chosen/bootloader/count`; this
//! crate reads it and clears it through the property mailbox, the same messages `vcmailbox` sends:
//!
//! - get: tag `0x0003008d`, `vcmailbox 0x0003008d 4 4 0` (`conditional.adoc`, `boot_count`);
//! - clear: tag `0x0003808d` with the value zero, `vcmailbox 0x0003808d 4 4 0`, the same
//!   documentation's "Clear boot_count by setting it to zero".
//!
//! The message is one 28-byte buffer: size, request code `0`, the tag, the value's size (4), a
//! request code, the value, and the end tag `0`. The reply repeats it with the code `0x80000000`
//! set on success and `0x80000000 | 4` on the tag. The ioctl is `_IOWR(100, 0, char *)`, from the
//! kernel's `drivers/firmware/raspberrypi.c` (`IOCTL_MBOX_PROPERTY`); the argument is the buffer
//! itself. The device path is given by the caller, so the tests use an ordinary file.
//!
//! One more tag is sent, once, by [`Mailbox::request_rpiboot`]: the firmware's set_reboot_order
//! (`0x0003808b`, value 3 = RPIBOOT), `vcmailbox 0x0003808b 4 4 0x3`, as the dev image's own
//! `usb-boot` script sends it. It applies to the NEXT BOOT ONLY and clears itself; the bootloader's
//! stored `BOOT_ORDER` is never changed. BCM2712 boards (the Pi 5 class) only. RPIBOOT has no timeout:
//! the board then waits for a USB host until it is flashed or power-cycled. Nothing else here
//! changes the firmware's configuration, and nothing reads the device-tree files (those are the
//! caller's, see `lemnos-driver-system-slots` and `lemnos-slot-init`).
//!
//! [`Mailbox::throttled`] reads the firmware's throttled state, tag `0x00030046`
//! (`RPI_FIRMWARE_GET_THROTTLED` in the Raspberry Pi kernel's `raspberrypi-firmware.h`), with the
//! value 0. The kernel's `raspberrypi-hwmon` sends `0xffff` instead, which asks the firmware to
//! clear the sticky bits after the read; the value 0 leaves them, so they say what happened since
//! boot (or since the last clear). The bits are decoded by [`Throttled`].

#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

use lemnos_linux_sys::iowr;

/// The mailbox's ioctl: `_IOWR(100, 0, char *)`.
pub const IOCTL_MBOX_PROPERTY: u32 = iowr::<*mut u8>(b'd', 0);
/// The tag that reads the boot count.
pub const TAG_GET_BOOT_COUNT: u32 = 0x0003_008d;
/// The tag that sets the boot count (the clear sends the value zero).
pub const TAG_SET_BOOT_COUNT: u32 = 0x0003_808d;
/// The tag that sets the reboot order for the next boot only.
pub const TAG_SET_REBOOT_ORDER: u32 = 0x0003_808b;
/// The tag that reads the throttled state.
pub const TAG_GET_THROTTLED: u32 = 0x0003_0046;
/// The reboot order value for RPIBOOT.
pub const REBOOT_ORDER_RPIBOOT: u32 = 0x3;
/// The default device node.
pub const DEFAULT_DEVICE: &str = "/dev/vcio";

/// The message length in bytes: seven words.
pub const MESSAGE_BYTES: usize = 28;
/// The request code, and the reply code's success bit.
const REQUEST: u32 = 0;
const RESPONSE_OK: u32 = 0x8000_0000;
/// The end tag.
const END: u32 = 0;

/// The message as the mailbox takes it: seven words, in a buffer aligned for the kernel's copy.
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Message(pub [u32; 8]);

impl Message {
    /// A request for `tag` with a 4-byte value. `value` is sent for a set and zero for a get.
    pub fn request(tag: u32, value: u32) -> Self {
        Self([
            MESSAGE_BYTES as u32,
            REQUEST,
            tag,
            4,
            REQUEST,
            value,
            END,
            0,
        ])
    }

    /// Whether the firmware's answer says it took the request (word 1).
    pub fn took_it(&self) -> bool {
        self.0[1] == RESPONSE_OK
    }

    /// The 4-byte value of a reply to `tag`. `None` when the reply's size, code, tag or end tag is
    /// not the one the request asked for.
    pub fn reply_value(&self, tag: u32) -> Option<u32> {
        let w = &self.0;
        let ok = w[0] == MESSAGE_BYTES as u32
            && w[1] == RESPONSE_OK
            && w[2] == tag
            && w[3] == 4
            && w[4] == (RESPONSE_OK | 4)
            && w[6] == END;
        ok.then_some(w[5])
    }
}

/// The firmware's throttled state: the word [`Mailbox::throttled`] reads. Bits 0 to 3 are now,
/// bits 16 to 19 the same four since boot or the last clear (sticky).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Throttled(pub u32);

impl Throttled {
    /// The supply is below the firmware's under-voltage threshold now.
    pub const UNDER_VOLTAGE: u32 = 1 << 0;
    /// The ARM frequency is capped now.
    pub const FREQUENCY_CAPPED: u32 = 1 << 1;
    /// The board is throttled now.
    pub const THROTTLED: u32 = 1 << 2;
    /// The soft temperature limit is active now.
    pub const SOFT_TEMPERATURE_LIMIT: u32 = 1 << 3;
    /// The sticky copy of a bit 0 to 3 is that bit shifted by this.
    pub const STICKY_SHIFT: u32 = 16;

    /// The word as `vcgencmd get_throttled` prints it, then each set bit by name, now and sticky:
    /// `0x50005 under-voltage-now throttled-now under-voltage-occurred throttled-occurred`, or
    /// `0x0 none`.
    #[must_use]
    pub fn describe(self) -> String {
        use std::fmt::Write as _;

        const NAMES: [(u32, &str); 4] = [
            (Throttled::UNDER_VOLTAGE, "under-voltage"),
            (Throttled::FREQUENCY_CAPPED, "frequency-capped"),
            (Throttled::THROTTLED, "throttled"),
            (Throttled::SOFT_TEMPERATURE_LIMIT, "soft-temperature-limit"),
        ];
        // Largest output (all 8 flags set) is under 192 bytes; one allocation covers every case.
        let mut out = String::with_capacity(if self.0 == 0 { 16 } else { 192 });
        let _ = write!(out, "0x{:x}", self.0);
        if self.0 == 0 {
            out.push_str(" none");
            return out;
        }
        for (bit, name) in NAMES {
            if self.0 & bit != 0 {
                out.push(' ');
                out.push_str(name);
                out.push_str("-now");
            }
        }
        for (bit, name) in NAMES {
            if self.0 & (bit << Self::STICKY_SHIFT) != 0 {
                out.push(' ');
                out.push_str(name);
                out.push_str("-occurred");
            }
        }
        out
    }
}

/// An open mailbox.
#[derive(Debug)]
pub struct Mailbox {
    file: File,
}

/// The mailbox nodes held across a daemon's drop of root, by path: each opened once by [`hold`].
static HELD: std::sync::Mutex<Vec<(std::path::PathBuf, File)>> = std::sync::Mutex::new(Vec::new());

/// Opens the mailbox device at `path` now (as root, before a daemon drops to its own user) and keeps
/// the descriptor for the process's life, so a later [`Mailbox::open`] of the same path takes a copy
/// of it instead of opening the node by name. The node is `root:root 0600` on a board until a rule
/// gives it out, and the daemon's user can't open it. Holding it again is a no-op.
///
/// # Errors
/// The open's error.
pub fn hold(path: &Path) -> io::Result<()> {
    let mut held = HELD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if held.iter().any(|(at, _)| at == path) {
        return Ok(());
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    held.push((path.to_path_buf(), file));
    Ok(())
}

impl Mailbox {
    /// Opens the mailbox device at `path`: a copy of the descriptor [`hold`] kept for it, or the node
    /// opened by name. Nothing is sent.
    pub fn open(path: &Path) -> io::Result<Self> {
        let held = HELD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, file)) = held.iter().find(|(at, _)| at == path) {
            return Ok(Self {
                file: file.try_clone()?,
            });
        }
        drop(held);
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self { file })
    }

    /// The boot count the firmware holds, `0` to `255`.
    pub fn boot_count(&self) -> io::Result<u8> {
        let value = self.exchange(TAG_GET_BOOT_COUNT, 0)?;
        u8::try_from(value).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))
    }

    /// The firmware's throttled state, read without clearing its sticky bits.
    ///
    /// # Errors
    /// The ioctl's error, or `InvalidData` for a reply that is not one to this tag.
    pub fn throttled(&self) -> io::Result<Throttled> {
        self.exchange(TAG_GET_THROTTLED, 0).map(Throttled)
    }

    /// Clears the boot count to zero.
    pub fn clear_boot_count(&self) -> io::Result<()> {
        self.exchange(TAG_SET_BOOT_COUNT, 0).map(drop)
    }

    /// Asks the firmware to boot into RPIBOOT at the NEXT boot only. The caller restarts. The reply's
    /// second word is checked: it is `0x80000000` when the firmware took the request, and anything
    /// else is an error. To confirm on a board: the request itself, and that `/dev/vcio` exists in
    /// the initramfs when it is made (`testing/board-runs/I5i6.md`).
    pub fn request_rpiboot(&self) -> io::Result<()> {
        let message = self.send(Message::request(TAG_SET_REBOOT_ORDER, REBOOT_ORDER_RPIBOOT))?;
        if message.took_it() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "the firmware did not take the reboot order: answer word 0x{:08x}",
                message.0[1]
            )))
        }
    }

    /// One request and its reply, through the ioctl.
    fn exchange(&self, tag: u32, value: u32) -> io::Result<u32> {
        let message = self.send(Message::request(tag, value))?;
        message
            .reply_value(tag)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "mailbox reply malformed"))
    }

    /// Sends `message` and returns the buffer as the firmware answered it.
    fn send(&self, mut message: Message) -> io::Result<Message> {
        // SAFETY: `IOCTL_MBOX_PROPERTY` takes the message buffer itself. `message` is a live,
        // exclusive, 16-byte-aligned buffer of eight words, of which the kernel reads and writes
        // the first `MESSAGE_BYTES` bytes, so the kernel stays inside it.
        let rc = unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                IOCTL_MBOX_PROPERTY as _,
                message.0.as_mut_ptr(),
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The throttled read is the kernel's tag with the value 0, so the sticky bits stay.
    #[test]
    fn the_throttled_read_sends_the_kernels_tag_and_clears_nothing() {
        assert_eq!(TAG_GET_THROTTLED, 0x0003_0046);
        let m = Message::request(TAG_GET_THROTTLED, 0);
        assert_eq!(&m.0[..7], &[28, 0, 0x0003_0046, 4, 0, 0, 0]);
        let reply = Message([28, 0x8000_0000, 0x0003_0046, 4, 0x8000_0004, 0x5_0005, 0, 0]);
        assert_eq!(reply.reply_value(TAG_GET_THROTTLED), Some(0x5_0005));
    }

    /// Each bit is named, now and sticky, in the order of the bits.
    #[test]
    fn the_throttled_word_is_named_bit_by_bit() {
        assert_eq!(Throttled(0).describe(), "0x0 none");
        assert_eq!(
            Throttled(0x5_0005).describe(),
            "0x50005 under-voltage-now throttled-now under-voltage-occurred throttled-occurred"
        );
        assert_eq!(
            Throttled(0xa_000a).describe(),
            "0xa000a frequency-capped-now soft-temperature-limit-now frequency-capped-occurred soft-temperature-limit-occurred"
        );
    }

    /// The tags are the firmware's: `boot_count` read and set, from `conditional.adoc`.
    #[test]
    fn the_tags_are_the_documented_ones() {
        assert_eq!(TAG_GET_BOOT_COUNT, 0x0003_008d);
        assert_eq!(TAG_SET_BOOT_COUNT, 0x0003_808d);
        assert_eq!(TAG_SET_BOOT_COUNT, TAG_GET_BOOT_COUNT | 0x8000);
    }

    /// The ioctl is `_IOWR(100, 0, char *)`: the pointer's size is the LP64 or 32-bit one.
    #[test]
    fn the_ioctl_is_the_kernels_number() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(IOCTL_MBOX_PROPERTY, 0xC008_6400);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(IOCTL_MBOX_PROPERTY, 0xC004_6400);
    }

    /// The RPIBOOT request is `vcmailbox 0x0003808b 4 4 0x3`, and only the OK word means taken.
    #[test]
    fn the_rpiboot_request_is_the_dev_images_and_only_the_ok_word_means_taken() {
        let mut message = Message::request(TAG_SET_REBOOT_ORDER, REBOOT_ORDER_RPIBOOT);
        assert_eq!(message.0, [28, 0, 0x0003_808b, 4, 0, 3, 0, 0]);
        assert!(!message.took_it());
        message.0[1] = RESPONSE_OK;
        assert!(message.took_it());
        message.0[1] = RESPONSE_OK | 1;
        assert!(!message.took_it());
    }

    /// The get message is the documentation's: `0x1c 0 0x0003008d 4 0 0 0`.
    #[test]
    fn the_get_message_has_the_documented_layout() {
        let m = Message::request(TAG_GET_BOOT_COUNT, 0);
        assert_eq!(&m.0[..7], &[28, 0, 0x0003_008d, 4, 0, 0, 0]);
    }

    /// The clear message carries the value zero, as `vcmailbox 0x0003808d 4 4 0` does.
    #[test]
    fn the_clear_message_sends_zero() {
        let m = Message::request(TAG_SET_BOOT_COUNT, 0);
        assert_eq!(&m.0[..7], &[28, 0, 0x0003_808d, 4, 0, 0, 0]);
    }

    /// A documented reply decodes to its value: `boot_count` 3 in the documentation's example.
    #[test]
    fn a_documented_reply_decodes_to_the_count() {
        let reply = Message([28, 0x8000_0000, 0x0003_008d, 4, 0x8000_0004, 3, 0, 0]);
        assert_eq!(reply.reply_value(TAG_GET_BOOT_COUNT), Some(3));
    }

    /// A reply with the wrong tag, a failed code, or no end tag is malformed.
    #[test]
    fn a_malformed_reply_is_refused() {
        let good = [28, 0x8000_0000, 0x0003_008d, 4, 0x8000_0004, 3, 0, 0];
        for (index, bad) in [(1, 0), (2, 0x0003_808d), (4, 4), (6, 9)] {
            let mut words = good;
            words[index] = bad;
            assert_eq!(
                Message(words).reply_value(TAG_GET_BOOT_COUNT),
                None,
                "word {index} = {bad:#x} must be refused"
            );
        }
    }

    /// A held node is opened from its held descriptor once the node can no longer be opened by
    /// name, as on a board after the daemon's drop of root (`/dev/vcio` is `root:root 0600`).
    #[test]
    fn a_held_mailbox_is_opened_after_its_node_can_no_longer_be() {
        use std::os::unix::fs::PermissionsExt;
        let dir = lemnos_scratch::Scratch::adopt(
            std::env::temp_dir().join(format!("rpi-fw-sys-held-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir).unwrap();
        let node = dir.join("vcio");
        std::fs::write(&node, b"").unwrap();
        let other = dir.join("other");
        std::fs::write(&other, b"").unwrap();
        hold(&node).unwrap();
        hold(&node).unwrap();
        for path in [&node, &other] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        // Root opens any mode: the check means something only for a user the mode stops.
        let stopped = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&other)
            .is_err();
        let held = Mailbox::open(&node);
        let unheld = Mailbox::open(&other);
        assert!(held.is_ok(), "the held node opens: {held:?}");
        if stopped {
            assert!(
                unheld.is_err(),
                "a node not held is opened by name, and refused"
            );
        }
    }

    /// A device that is not there is an error, and an ordinary file is not a mailbox: the ioctl
    /// fails and the error is returned, not a count.
    #[test]
    fn a_missing_or_non_mailbox_device_is_an_error() {
        let dir = lemnos_scratch::Scratch::adopt(
            std::env::temp_dir().join(format!("rpi-fw-sys-{}", std::process::id())),
        );
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("no-such-vcio");
        assert!(Mailbox::open(&missing).is_err());
        let plain = dir.join("plain");
        std::fs::write(&plain, b"not a mailbox").unwrap();
        let mailbox = Mailbox::open(&plain).unwrap();
        assert!(mailbox.boot_count().is_err());
        assert!(mailbox.clear_boot_count().is_err());
    }
}
