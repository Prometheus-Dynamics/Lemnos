//! Zero-allocation directory scanning and relative attribute reads over an open directory
//! descriptor (`getdents64` + `openat`).
//!
//! Used by sysfs telemetry drivers that scan dynamic kernel trees (such as `/sys/bus/usb/devices`,
//! where entries are symlinks to device directories) without heap allocations in steady state.
//!
//! Each system call sits in its own `unsafe` block with a `SAFETY` note.

use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// Kernel `struct linux_dirent64` header size before `d_name`:
/// `d_ino: u64` (8) + `d_off: i64` (8) + `d_reclen: u16` (2) + `d_type: u8` (1) = 19 bytes.
const DIRENT64_NAME_OFFSET: usize = 19;

/// Walks every entry in `dir` except `.` and `..`, invoking `visit` with each entry's NUL-terminated
/// name. Uses caller-provided `buf` and performs no heap allocations.
pub fn for_each_entry(
    dir: BorrowedFd<'_>,
    buf: &mut [u8],
    mut visit: impl FnMut(&CStr),
) -> io::Result<()> {
    if buf.len() < DIRENT64_NAME_OFFSET + 2 {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // SAFETY: `dir` is a valid open directory descriptor; rewinding to offset 0 resets directory
    // iteration from the beginning.
    let seek_rc = unsafe { libc::lseek(dir.as_raw_fd(), 0, libc::SEEK_SET) };
    if seek_rc < 0 {
        return Err(io::Error::last_os_error());
    }

    loop {
        // SAFETY: `dir` is a valid open directory descriptor and `buf` is a valid writable byte
        // slice of length `buf.len()` for the duration of the `getdents64` syscall.
        let n = unsafe {
            libc::syscall(
                libc::SYS_getdents64,
                dir.as_raw_fd(),
                buf.as_mut_ptr(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let n = n as usize;
        if n == 0 {
            break;
        }
        let mut pos = 0usize;
        while pos + DIRENT64_NAME_OFFSET <= n {
            let reclen = u16::from_ne_bytes([buf[pos + 16], buf[pos + 17]]) as usize;
            if reclen < DIRENT64_NAME_OFFSET || pos + reclen > n {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            let name_bytes = &buf[pos + DIRENT64_NAME_OFFSET..pos + reclen];
            if let Ok(name) = CStr::from_bytes_until_nul(name_bytes) {
                let raw = name.to_bytes();
                if raw != b"." && raw != b".." {
                    visit(name);
                }
            }
            pos += reclen;
        }
    }
    Ok(())
}

/// Opens subdirectory `name` relative to `parent` (following symlinks, as sysfs device entries are
/// symlinks), read-only and close-on-exec, with no heap allocation.
pub fn open_dir_at(parent: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    // SAFETY: `parent` is a valid directory fd and `name` is a NUL-terminated C string.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a fresh non-negative file descriptor owned exclusively here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Reads attribute file `name` relative to `dir` into `out`, returning the number of bytes read,
/// with no heap allocation.
pub fn read_file_at(dir: BorrowedFd<'_>, name: &CStr, out: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `dir` is a valid directory fd and `name` is a NUL-terminated C string.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a fresh non-negative file descriptor owned exclusively here.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut total = 0usize;
    while total < out.len() {
        let dst = &mut out[total..];
        // SAFETY: `owned` is a valid open file descriptor and `dst` is a valid writable slice.
        let n = unsafe { libc::read(owned.as_raw_fd(), dst.as_mut_ptr().cast(), dst.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            break;
        }
        total += n as usize;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::fd::AsFd;

    #[test]
    fn scans_entries_and_reads_relative_files() {
        let root = std::env::temp_dir().join(format!("lemnos-dir-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("1-1")).unwrap();
        fs::write(root.join("1-1/speed"), "480\n").unwrap();
        fs::create_dir_all(root.join("usb1")).unwrap();

        let dir = File::open(&root).unwrap();
        let mut buf = [0u8; 4096];
        let mut seen = Vec::new();
        let mut speed = Vec::new();
        for_each_entry(dir.as_fd(), &mut buf, |name| {
            let s = name.to_string_lossy().into_owned();
            if let Ok(sub) = open_dir_at(dir.as_fd(), name) {
                let mut fbuf = [0u8; 32];
                if let Ok(n) = read_file_at(sub.as_fd(), c"speed", &mut fbuf) {
                    speed.extend_from_slice(&fbuf[..n]);
                }
            }
            seen.push(s);
        })
        .unwrap();
        seen.sort();
        assert_eq!(seen, vec!["1-1", "usb1"]);
        assert_eq!(speed, b"480\n");

        let _ = fs::remove_dir_all(&root);
    }
}
