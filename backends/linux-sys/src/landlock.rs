//! Landlock (`landlock(7)`): a process takes away its own right to read files and directories
//! outside the ones it names, and every process it starts inherits that. No privilege is needed.
//!
//! The gate's test launcher uses it so a test reads only the inputs its crate declares: a read of
//! anything else is refused, and the test fails where an undeclared input would otherwise have
//! gone unseen by the key its result is kept under. Only reading is restricted; writing, running
//! programs and everything else are left as they were.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `LANDLOCK_ACCESS_FS_READ_FILE`.
const READ_FILE: u64 = 1 << 2;
/// `LANDLOCK_ACCESS_FS_READ_DIR`.
const READ_DIR: u64 = 1 << 3;
/// `LANDLOCK_RULE_PATH_BENEATH`.
const RULE_PATH_BENEATH: libc::c_int = 1;
/// `LANDLOCK_CREATE_RULESET_VERSION`.
const CREATE_RULESET_VERSION: u32 = 1;

/// `struct landlock_ruleset_attr`, as its first version has it (only filesystem accesses).
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

/// `struct landlock_path_beneath_attr` (packed in the kernel's header).
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The Landlock ABI version the kernel offers; an error when Landlock is off or absent.
///
/// # Errors
///
/// `landlock_create_ruleset(2)` fails: `ENOSYS` (not built in) or `EOPNOTSUPP` (not enabled).
pub fn abi_version() -> io::Result<u32> {
    // SAFETY: with LANDLOCK_CREATE_RULESET_VERSION the attribute pointer must be null and its size
    // zero; the call only returns the version.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    u32::try_from(rc).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

/// A ruleset that handles reading: once applied, a file or directory is readable only beneath a
/// path allowed in it.
pub struct ReadRuleset {
    fd: OwnedFd,
}

impl ReadRuleset {
    /// A new ruleset, nothing allowed yet.
    ///
    /// # Errors
    ///
    /// `landlock_create_ruleset(2)` fails (Landlock off or absent).
    pub fn new() -> io::Result<Self> {
        let attr = RulesetAttr {
            handled_access_fs: READ_FILE | READ_DIR,
        };
        // SAFETY: `attr` is a live, initialised ruleset attribute of the size passed; flags are 0.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        let raw = i32::try_from(rc).map_err(|_| io::Error::from_raw_os_error(libc::EBADF))?;
        // SAFETY: the call returned a new descriptor that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        Ok(Self { fd })
    }

    /// Allows reading `path` and, for a directory, everything beneath it.
    ///
    /// # Errors
    ///
    /// The path can't be opened, or `landlock_add_rule(2)` fails.
    pub fn allow(&self, path: &Path) -> io::Result<()> {
        let target = File::options()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(path)?;
        let allowed = if target.metadata()?.is_dir() {
            READ_FILE | READ_DIR
        } else {
            READ_FILE
        };
        let attr = PathBeneathAttr {
            allowed_access: allowed,
            parent_fd: target.as_raw_fd(),
        };
        // SAFETY: the ruleset descriptor and `target` are open for the call, and `attr` is a live
        // path-beneath attribute; flags are 0.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                self.fd.as_raw_fd(),
                RULE_PATH_BENEATH,
                &raw const attr,
                0u32,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Applies the ruleset to this thread, and through it to every process started after. Sets
    /// `no_new_privs` first, as Landlock requires of an unprivileged caller. Call it before any
    /// other thread is started: a thread started before keeps its own rights.
    ///
    /// # Errors
    ///
    /// `prctl(2)` or `landlock_restrict_self(2)` fails.
    pub fn restrict_self(self) -> io::Result<()> {
        // SAFETY: PR_SET_NO_NEW_PRIVS takes integer arguments only.
        let rc = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the ruleset descriptor is open for the call; flags are 0.
        let rc =
            unsafe { libc::syscall(libc::SYS_landlock_restrict_self, self.fd.as_raw_fd(), 0u32) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
