//! The version line: `lemnosd --version` and the first line every start writes to stderr carry the
//! package version and the source commit the build embedded (`LEMNOS_BUILT_REV`).

use std::process::Command;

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
    assert_eq!(stderr.lines().next(), Some(expected().as_str()), "{stderr}");
}
