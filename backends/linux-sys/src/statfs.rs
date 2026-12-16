//! How much room a filesystem has.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Space and inode counters for one mounted filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FsStats {
    /// Total filesystem capacity in bytes.
    pub total_bytes: u64,
    /// Bytes available to unprivileged writers (`f_bavail * f_frsize`).
    pub available_bytes: u64,
    /// Total free bytes (`f_bfree * f_frsize`).
    pub free_bytes: u64,
    /// Total inode count (`f_files`).
    pub inodes_total: u64,
    /// Inodes available to unprivileged writers (`f_favail`).
    pub inodes_free: u64,
    /// True when the mount has `ST_RDONLY` set.
    pub readonly: bool,
}

#[allow(clippy::useless_conversion)]
fn from_statvfs(stat: &libc::statvfs) -> FsStats {
    let frsize = u64::from(stat.f_frsize);
    FsStats {
        total_bytes: u64::from(stat.f_blocks).saturating_mul(frsize),
        available_bytes: u64::from(stat.f_bavail).saturating_mul(frsize),
        free_bytes: u64::from(stat.f_bfree).saturating_mul(frsize),
        inodes_total: u64::from(stat.f_files),
        inodes_free: u64::from(stat.f_favail),
        readonly: (stat.f_flag & libc::ST_RDONLY) != 0,
    }
}

/// Queries filesystem counters for an already-open file or directory descriptor with no heap
/// allocation.
pub fn fstatvfs(fd: BorrowedFd<'_>) -> io::Result<FsStats> {
    // SAFETY: `statvfs` is plain data; all zeros is a valid value of it.
    let mut stat: libc::statvfs = unsafe { core::mem::zeroed() };
    // SAFETY: `fd` is a valid borrowed descriptor and `stat` is a writable `libc::statvfs`.
    let rc = unsafe { libc::fstatvfs(fd.as_raw_fd(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(from_statvfs(&stat))
}

fn stat(path: &Path) -> io::Result<libc::statvfs> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `statvfs` is plain data; all zeros is a valid value of it.
    let mut stat: libc::statvfs = unsafe { core::mem::zeroed() };
    // SAFETY: `path` is a NUL-terminated string and `stat` a writable `statvfs`, both alive for
    // the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(stat)
}

/// The bytes an unprivileged writer may still use on the filesystem that holds `path`.
// The fields are narrower than 64 bits on some 32-bit targets.
#[allow(clippy::useless_conversion)]
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let stat = stat(path)?;
    Ok(u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
}

/// The size of the filesystem that holds `path`, in bytes.
#[allow(clippy::useless_conversion)]
pub fn total_bytes(path: &Path) -> io::Result<u64> {
    let stat = stat(path)?;
    Ok(u64::from(stat.f_blocks).saturating_mul(u64::from(stat.f_frsize)))
}

/// Linux `statfs.f_type` magic values (`include/uapi/linux/magic.h`) for memory-backed filesystems
/// whose contents do not survive a reboot.
const TMPFS_MAGIC: u64 = 0x0102_1994;
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Whether `path` lives on a memory-backed filesystem (`tmpfs` or `ramfs`) whose contents do not
/// survive a reboot.
pub fn is_volatile(path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: `statfs` is plain data; all zeros is a valid value of it.
    let mut stat: libc::statfs = unsafe { core::mem::zeroed() };
    // SAFETY: `path` is a NUL-terminated string and `stat` a writable `statfs`, both alive for
    // the call.
    if unsafe { libc::statfs(path.as_ptr(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Linux filesystem magics are 32-bit values; masking avoids sign-extension on 32-bit targets
    // where `f_type` is signed.
    #[allow(clippy::unnecessary_cast)]
    let magic = (stat.f_type as u64) & 0xffff_ffff;
    Ok(matches!(magic, TMPFS_MAGIC | RAMFS_MAGIC))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_has_room_and_a_missing_one_says_so() {
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
        let missing = free_bytes(Path::new("/nonexistent/lemnos")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn a_directory_is_in_a_filesystem_of_some_size() {
        let total = total_bytes(&std::env::temp_dir()).unwrap();
        assert!(total >= free_bytes(&std::env::temp_dir()).unwrap());
    }

    #[test]
    fn fstatvfs_matches_path_query() {
        let dir = std::fs::File::open(std::env::temp_dir()).unwrap();
        let stats = fstatvfs(std::os::fd::AsFd::as_fd(&dir)).unwrap();
        assert!(stats.total_bytes > 0);
        assert!(stats.total_bytes >= stats.available_bytes);
        assert!(!stats.readonly);
    }

    #[test]
    fn is_volatile_distinguishes_proc_missing_and_mounted_tmpfs() {
        assert!(!is_volatile(Path::new("/proc")).unwrap());
        let missing = is_volatile(Path::new("/nonexistent/lemnos")).unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        if let Ok(mounts) = std::fs::read_to_string("/proc/mounts") {
            let tmpfs_mount = mounts.lines().find_map(|line| {
                let mut parts = line.split_whitespace();
                let _dev = parts.next()?;
                let point = parts.next()?;
                let fstype = parts.next()?;
                (fstype == "tmpfs" && !point.contains('\\')).then_some(point)
            });
            if let Some(point) = tmpfs_mount {
                assert!(is_volatile(Path::new(point)).unwrap(), "{point} is tmpfs");
            }
        }
    }
}
