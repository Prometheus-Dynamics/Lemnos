//! The board's slot files, shared by the `system-slots` driver, which writes them, and
//! `lemnos-slot-init`, the initramfs program that boots a slot from them.
//!
//! - [`store`]: where each file is, the board's state, each slot's record, atomic replacement.
//! - [`manifest`]: a slot's `slot.json`, schema 3, and the dm-verity table it gives.
//! - [`records`]: the boot records' formats: `tryboot`, `file` and `uboot`.
//! - [`ubi`]: slots on raw NAND: images and the record as UBI volumes.
//! - [`boots`]: the boot history, one line per boot.
//! - [`json`]: the small JSON reader both use.
//! - [`twocopy`]: two-copy records, written one sector at a time; [`bootfat`] places their files.
//! - [`signing`]: the signature policy both signed installs apply (slot bundles and first flash).
//! - [`bootfat`] also reads a boot file through its chain, and [`bootcheck`] hashes each slot's
//!   boot files against the manifest (every boot, and lemnosd's check).
//!
//! Plain `std`, so the initramfs program stays small; the `linux` feature adds the UBI ioctls.

pub mod arrival;
pub mod bayfat;
pub mod bays;
pub mod boot_node;
pub mod boot_raw;
pub mod bootadd;
pub mod bootcheck;
pub mod bootfat;
pub mod bootimage;
pub mod boots;
pub mod bundle;
pub mod disk;
pub mod fallback;
pub mod fatadd;
pub mod fatimage;
pub mod firmware;
pub mod flush;
pub mod goodboot;
pub mod gpt;
pub mod grow;
pub mod json;
pub mod layout;
pub mod manifest;
pub mod mbr;
pub mod owner;
pub mod records;
pub mod restore;
pub mod security;
pub mod signing;
pub mod store;
pub mod tar;
pub mod twocopy;
pub mod ubi;
pub mod uboot_env;
pub mod verity;

/// Reads exactly `buf.len()` bytes starting at `offset` in `file` without relying on a shared
/// cursor position on Unix; uses `seek_read` in a loop on Windows.
#[cfg(unix)]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    buf: &mut [u8],
    offset: u64,
) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
}

#[cfg(windows)]
pub(crate) fn read_exact_at(
    file: &std::fs::File,
    mut buf: &mut [u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "failed to fill whole buffer",
                ));
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset = offset.checked_add(n as u64).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "file offset overflow")
                })?;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes all of `buf` starting at `offset` in `file` without relying on a shared cursor position
/// on Unix; uses `seek_write` in a loop on Windows.
#[cfg(unix)]
pub(crate) fn write_all_at(file: &std::fs::File, buf: &[u8], offset: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, buf, offset)
}

#[cfg(windows)]
pub(crate) fn write_all_at(
    file: &std::fs::File,
    mut buf: &[u8],
    mut offset: u64,
) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer",
                ));
            }
            Ok(n) => {
                buf = &buf[n..];
                offset = offset.checked_add(n as u64).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidInput, "file offset overflow")
                })?;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A directory for one test, removed after it.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            // The time keeps the name apart from one an earlier run with the same process id left.
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos());
            let dir = std::env::temp_dir().join(format!(
                "lemnos-slot-store-{label}-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            // Whatever is at the name is not ours to keep: clear it, then make the directory.
            if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                let _ = fs::remove_dir_all(&dir);
            } else {
                let _ = fs::remove_file(&dir);
            }
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}
