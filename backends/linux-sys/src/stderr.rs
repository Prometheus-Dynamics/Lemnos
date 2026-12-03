//! Log lines written to file descriptor 2 without `std::io::stderr`'s lock.
//!
//! A process forked from a thread while another thread of it holds the stderr lock inherits that
//! lock, held by a thread the child does not have. A write through `std::io::stderr` in the child
//! then waits on the lock in a futex call, which a seccomp filter that allows only the helper's
//! calls kills the child for (SIGSYS). A `write` call takes no lock, so a forked helper logs
//! through this instead.
//!
//! # The monotonic stamp
//!
//! A line on a console, a terminal or a file carries no time of its own, so a process that asks
//! for it ([`stamp_unless_journal`]) has each line start with `CLOCK_MONOTONIC` in the form the
//! journal shows it, `[    5.123456] `. A line that goes to the journal is not stamped: the journal
//! times every line itself. Standard error is the journal when systemd's `JOURNAL_STREAM` names its
//! device and inode. The decision is made once, at the call; a line reads only the stored answer
//! and the clock, so a forked helper under a seccomp filter makes no call the decision needed.

use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

/// Syslog priority levels for systemd journal prefixes (`SyslogLevelPrefix=yes`) and runtime
/// filtering (`LEMNOS_LOG` / `--log-level`).
///
/// Ordered from most severe (`Error = 3`) to most verbose (`Debug = 7`), matching RFC 5424 and
/// systemd's `<N>` prefixes, so a message at `level` is emitted when `level <= max_level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
    /// Fatal or unrecoverable error (`<3>`).
    Error = 3,
    /// Recoverable fault, refusal or degradation (`<4>`).
    Warn = 4,
    /// Normal start-up and state-change event (`<6>`).
    Info = 6,
    /// Diagnostic detail (`<7>`).
    Debug = 7,
}

impl LogLevel {
    /// Parses a log level name (`error`, `warn`, `info`, `debug`, case-insensitive).
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("error") {
            Some(Self::Error)
        } else if text.eq_ignore_ascii_case("warn") || text.eq_ignore_ascii_case("warning") {
            Some(Self::Warn)
        } else if text.eq_ignore_ascii_case("info") {
            Some(Self::Info)
        } else if text.eq_ignore_ascii_case("debug") {
            Some(Self::Debug)
        } else {
            None
        }
    }

    /// The canonical name of this level.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }

    /// The systemd syslog priority prefix (`<3>`, `<4>`, `<6>`, `<7>`).
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Self::Error => "<3>",
            Self::Warn => "<4>",
            Self::Info => "<6>",
            Self::Debug => "<7>",
        }
    }

    const fn from_u8(value: u8) -> Self {
        match value {
            3 => Self::Error,
            4 => Self::Warn,
            7 => Self::Debug,
            _ => Self::Info,
        }
    }
}

/// Active maximum log level for [`log`]. Default: [`LogLevel::Info`].
static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Info as u8);

/// Sets the active log level for [`log`] and [`enabled`].
pub fn set_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Relaxed);
}

/// The active log level.
#[must_use]
pub fn level() -> LogLevel {
    LogLevel::from_u8(LEVEL.load(Ordering::Relaxed))
}

/// Whether messages at `level` pass the active filter.
#[must_use]
pub fn enabled(level: LogLevel) -> bool {
    (level as u8) <= LEVEL.load(Ordering::Relaxed)
}

/// Strips a leading systemd syslog level prefix (`<0>`..`<7>`) if present.
#[must_use]
pub fn strip_level(line: &str) -> &str {
    let bytes = line.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'<' && (b'0'..=b'7').contains(&bytes[1]) && bytes[2] == b'>'
    {
        &line[3..]
    } else {
        line
    }
}

/// Whether each line starts with the monotonic stamp. Off until [`stamp_unless_journal`] turns it on.
static STAMP: AtomicBool = AtomicBool::new(false);

/// The longest stamp: `[` and 20 digits of seconds, `.`, 6 digits, `] `.
const STAMP_MAX: usize = 30;

/// Decides once whether lines are stamped: yes unless standard error is the journal. Returns the
/// answer. Called at the start of a process, before its first line and before it forks a helper.
pub fn stamp_unless_journal() -> bool {
    let journal = std::env::var("JOURNAL_STREAM").ok();
    let wanted = stamp_wanted(journal.as_deref(), stderr_dev_ino());
    STAMP.store(wanted, Ordering::Relaxed);
    wanted
}

/// Whether lines are stamped now.
pub fn stamping() -> bool {
    STAMP.load(Ordering::Relaxed)
}

/// The decision itself: no stamp only when `JOURNAL_STREAM` (`<device>:<inode>`, in decimal) names
/// standard error's own device and inode. Unset, malformed, or naming another file (standard error
/// was redirected after systemd set it), and the line is stamped.
#[must_use]
pub fn stamp_wanted(journal_stream: Option<&str>, stderr: Option<(u64, u64)>) -> bool {
    let named = journal_stream.and_then(|value| {
        let (dev, ino) = value.split_once(':')?;
        Some((dev.parse::<u64>().ok()?, ino.parse::<u64>().ok()?))
    });
    match (named, stderr) {
        (Some(named), Some(stderr)) => named != stderr,
        _ => true,
    }
}

/// Standard error's device and inode, or `None` when it is closed or cannot be read.
fn stderr_dev_ino() -> Option<(u64, u64)> {
    let file = std::fs::File::from(std::io::stderr().as_fd().try_clone_to_owned().ok()?);
    let meta = file.metadata().ok()?;
    Some((meta.dev(), meta.ino()))
}

/// Writes the stamp for `ns` nanoseconds into `out` and returns its length: seconds right-aligned
/// in five places (wider when they need it), a point, six digits of microseconds, `] `. No
/// allocation.
#[must_use]
pub fn format_stamp(ns: u64, out: &mut [u8; STAMP_MAX]) -> usize {
    let secs = ns / 1_000_000_000;
    let micros = (ns % 1_000_000_000) / 1_000;
    let mut digits = [0u8; 20];
    let mut n = 0;
    let mut rest = secs;
    loop {
        digits[n] = b'0' + (rest % 10) as u8;
        n += 1;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    let mut len = 0;
    out[len] = b'[';
    len += 1;
    for _ in n..5 {
        out[len] = b' ';
        len += 1;
    }
    for i in (0..n).rev() {
        out[len] = digits[i];
        len += 1;
    }
    out[len] = b'.';
    len += 1;
    let mut place = 100_000;
    while place > 0 {
        out[len] = b'0' + ((micros / place) % 10) as u8;
        len += 1;
        place /= 10;
    }
    out[len] = b']';
    out[len + 1] = b' ';
    len + 2
}

/// `line` without its leading monotonic stamp, for a reader that matches what follows it; a line
/// with no stamp is returned whole.
#[must_use]
pub fn unstamped(line: &str) -> &str {
    let Some(rest) = line.strip_prefix('[') else {
        return line;
    };
    let Some((stamp, after)) = rest.split_once("] ") else {
        return line;
    };
    let digits = stamp.trim_start_matches(' ');
    match digits.split_once('.') {
        Some((secs, micros))
            if !secs.is_empty()
                && micros.len() == 6
                && secs
                    .bytes()
                    .chain(micros.bytes())
                    .all(|b| b.is_ascii_digit()) =>
        {
            after
        }
        _ => line,
    }
}

/// Writes `text` at `level` with its systemd `<N>` prefix when `level` passes the active filter.
/// Emits nothing (with no allocation or syscall) when filtered out.
pub fn log(level: LogLevel, text: &str) {
    if !enabled(level) {
        return;
    }
    let prefix = level.prefix();
    let mut stamp = [0u8; STAMP_MAX];
    let stamp_len = if stamping() {
        crate::time::monotonic_ns().map_or(0, |ns| format_stamp(ns, &mut stamp))
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(stamp_len + prefix.len() + text.len() + 1);
    bytes.extend_from_slice(&stamp[..stamp_len]);
    bytes.extend_from_slice(prefix.as_bytes());
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(b'\n');
    write_all_stderr(&bytes);
}

/// Writes `text` and a newline to standard error, in one `write` loop, after the monotonic stamp
/// when stamping is on. A failed write is dropped: a log line is not worth the process.
pub fn line(text: &str) {
    let mut stamp = [0u8; STAMP_MAX];
    let stamp_len = if stamping() {
        crate::time::monotonic_ns().map_or(0, |ns| format_stamp(ns, &mut stamp))
    } else {
        0
    };
    let mut bytes = Vec::with_capacity(stamp_len + text.len() + 1);
    bytes.extend_from_slice(&stamp[..stamp_len]);
    bytes.extend_from_slice(text.as_bytes());
    bytes.push(b'\n');
    write_all_stderr(&bytes);
}

fn write_all_stderr(mut rest: &[u8]) {
    while !rest.is_empty() {
        // SAFETY: `rest` is a live slice for the whole call, so its pointer and length are valid
        // for reading; descriptor 2 is only written, and a bad descriptor is an error return.
        let written = unsafe { libc::write(2, rest.as_ptr().cast(), rest.len()) };
        if written < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        rest = &rest[written as usize..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_error_that_is_the_journal_is_not_stamped() {
        assert!(!stamp_wanted(Some("8:12345"), Some((8, 12345))));
    }

    #[test]
    fn standard_error_that_is_not_the_journal_is_stamped() {
        // Redirected after systemd set the variable: another file.
        assert!(stamp_wanted(Some("8:12345"), Some((8, 99))));
        assert!(stamp_wanted(Some("8:12345"), Some((9, 12345))));
        // No systemd: a console, a terminal, a file.
        assert!(stamp_wanted(None, Some((8, 12345))));
        // Malformed or unreadable.
        for bad in ["", "8", "8:", ":1", "x:1", "8:1:2", "-8:1"] {
            assert!(stamp_wanted(Some(bad), Some((8, 1))), "{bad:?}");
        }
        assert!(stamp_wanted(Some("8:1"), None));
    }

    fn stamp_of(ns: u64) -> String {
        let mut out = [0u8; STAMP_MAX];
        let len = format_stamp(ns, &mut out);
        String::from_utf8(out[..len].to_vec()).unwrap()
    }

    /// The journal's monotonic form (`journalctl -o short-monotonic`): `[%5u.%06u]`.
    #[test]
    fn the_stamp_is_the_journals_monotonic_form() {
        assert_eq!(stamp_of(0), "[    0.000000] ");
        assert_eq!(stamp_of(5_123_456_789), "[    5.123456] ");
        assert_eq!(stamp_of(12_345_000_001_000), "[12345.000001] ");
        assert_eq!(stamp_of(123_456_000_000_000), "[123456.000000] ");
        assert_eq!(stamp_of(u64::MAX).len(), STAMP_MAX - 9);
    }

    #[test]
    fn a_reader_gets_the_line_back_without_its_stamp() {
        let stamp = stamp_of(5_123_456_789);
        let line = format!("{stamp}lemnosd: start trace: 5.1 exec");
        assert_eq!(unstamped(&line), "lemnosd: start trace: 5.1 exec");
        assert_eq!(
            unstamped(&format!("{}x", stamp_of(123_456_000_000_000))),
            "x"
        );
        // Not a stamp: kept whole.
        for kept in [
            "lemnosd: x",
            "[x] y",
            "[ 1.2] y",
            "[    .000001] y",
            "<4>lemnosd: w",
            "[1.000001]y",
        ] {
            assert_eq!(unstamped(kept), kept);
        }
    }

    #[test]
    fn log_level_parses_orders_and_strips_prefixes() {
        assert_eq!(LogLevel::parse("error"), Some(LogLevel::Error));
        assert_eq!(LogLevel::parse("WARN"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("warning"), Some(LogLevel::Warn));
        assert_eq!(LogLevel::parse("info"), Some(LogLevel::Info));
        assert_eq!(LogLevel::parse("Debug"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("trace"), None);
        assert_eq!(LogLevel::parse(""), None);

        assert!(LogLevel::Error < LogLevel::Warn);
        assert!(LogLevel::Warn < LogLevel::Info);
        assert!(LogLevel::Info < LogLevel::Debug);

        assert_eq!(LogLevel::Error.prefix(), "<3>");
        assert_eq!(LogLevel::Warn.prefix(), "<4>");
        assert_eq!(LogLevel::Info.prefix(), "<6>");
        assert_eq!(LogLevel::Debug.prefix(), "<7>");

        assert_eq!(strip_level("<3>lemnosd: err"), "lemnosd: err");
        assert_eq!(strip_level("<4>lemnosd: warn"), "lemnosd: warn");
        assert_eq!(strip_level("<6>lemnosd: info"), "lemnosd: info");
        assert_eq!(strip_level("<7>lemnosd: dbg"), "lemnosd: dbg");
        assert_eq!(strip_level("<8>lemnosd: bad"), "<8>lemnosd: bad");
        assert_eq!(strip_level("lemnosd: plain"), "lemnosd: plain");
    }
}
