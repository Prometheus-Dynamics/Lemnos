//! The version line: `lemnosd --version` and the first line every start writes to stderr carry the
//! package version and the source commit the build embedded (`LEMNOS_BUILT_REV`).

use std::process::Command;

use lemnos_linux_sys::stderr::{strip_level, unstamped};

/// The line the build made, as `--version` and the first stderr line print it.
fn expected() -> String {
    format!(
        "lemnosd {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("LEMNOS_BUILT_REV")
    )
}

/// The commit is 40 lowercase hex digits, or the literal `unknown` for a build with no git.
#[test]
fn built_rev_is_a_full_commit_or_unknown() {
    let rev = env!("LEMNOS_BUILT_REV");
    let full = rev.len() == 40
        && rev
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    assert!(rev == "unknown" || full, "{rev}");
}

#[test]
fn version_flag_prints_the_line_and_exits_zero() {
    let out = Command::new(env!("CARGO_BIN_EXE_lemnosd"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("{}\n", expected())
    );
    assert!(out.stderr.is_empty(), "version wrote to stderr");
}

/// What a standard error line says once its stamp and its priority prefix are taken off.
fn body(line: &str) -> &str {
    strip_level(unstamped(line))
}

/// The version line as standard error carries it: at the info priority, `<6>`.
fn expected_logged() -> String {
    format!("<6>{}", expected())
}

/// A start with a board that does not exist writes the version line first, then its refusal, and
/// touches no hardware: `--check` reads the board file and stops.
#[test]
fn first_stderr_line_carries_the_commit() {
    let out = Command::new(env!("CARGO_BIN_EXE_lemnosd"))
        .arg("--check")
        .env("LEMNOSD_BOARD", "/nonexistent/lemnos-version-test.toml")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    // A piped standard error is not the journal, so the line carries the monotonic stamp first.
    let first = stderr.lines().next().unwrap_or("");
    assert_ne!(first, unstamped(first), "not stamped: {stderr}");
    assert_eq!(unstamped(first), expected_logged(), "{stderr}");
    assert_eq!(body(first), expected(), "{stderr}");
}

/// Runs a `--check` start with standard error on `stderr_file` and `JOURNAL_STREAM` set to
/// `journal_stream`, and returns what it wrote there.
fn check_start_into(stderr_file: &std::path::Path, journal_stream: &str) -> String {
    let file = std::fs::File::create(stderr_file).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_lemnosd"))
        .arg("--check")
        .env("LEMNOSD_BOARD", "/nonexistent/lemnos-version-test.toml")
        .env("JOURNAL_STREAM", journal_stream)
        .stderr(file)
        .status()
        .unwrap();
    assert!(!status.success());
    std::fs::read_to_string(stderr_file).unwrap()
}

fn dev_ino(path: &std::path::Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).unwrap();
    format!("{}:{}", meta.dev(), meta.ino())
}

/// When standard error is the journal (`JOURNAL_STREAM` names its device and inode), the lines are
/// not stamped: the journal times each line itself. Each starts with its priority (`<6>`, `<3>`),
/// which the journal reads (`SyslogLevelPrefix=`).
#[test]
fn lines_to_the_journal_are_not_stamped() {
    let dir = lemnos_scratch::Scratch::new("lemnosd-stamp-journal");
    let log = dir.path().join("stderr");
    std::fs::File::create(&log).unwrap();
    let named = dev_ino(&log);
    let text = check_start_into(&log, &named);
    assert_eq!(dev_ino(&log), named, "the file was replaced, not rewritten");
    assert_eq!(
        text.lines().next(),
        Some(expected_logged().as_str()),
        "{text}"
    );
    for line in text.lines() {
        assert_eq!(unstamped(line), line, "stamped: {text}");
        assert_ne!(strip_level(line), line, "no priority: {text}");
    }
}

/// When standard error is something else (here a file, while `JOURNAL_STREAM` names another), every
/// line starts with the monotonic stamp, and the stamps never go back.
#[test]
fn lines_elsewhere_carry_the_monotonic_stamp() {
    let dir = lemnos_scratch::Scratch::new("lemnosd-stamp-file");
    let log = dir.path().join("stderr");
    let other = dir.path().join("other");
    std::fs::File::create(&other).unwrap();
    let text = check_start_into(&log, &dev_ino(&other));
    let mut last = 0.0f64;
    let mut count = 0;
    for line in text.lines() {
        let body = unstamped(line);
        assert_ne!(body, line, "a line without its stamp: {text}");
        assert_ne!(
            strip_level(body),
            body,
            "no priority after the stamp: {text}"
        );
        let stamp: f64 = line[1..line.len() - body.len() - 2].trim().parse().unwrap();
        assert!(stamp >= last, "the stamps went back: {text}");
        last = stamp;
        count += 1;
    }
    assert!(count >= 2, "{text}");
    assert_eq!(body(text.lines().next().unwrap()), expected());
}
