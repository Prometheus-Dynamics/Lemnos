//! Build-script helper that embeds the Lemnos source commit in a binary.
//!
//! A build script calls [`emit`]. It works out the commit, then prints the `cargo:` lines that
//! make the binary carry `<package> <version> (<commit>)` in `LEMNOS_VERSION_LINE` and the bare
//! commit in `LEMNOS_BUILT_REV`.
//!
//! Where the commit comes from, in order:
//! 1. `LEMNOS_SOURCE_REV`, set by the image builder. It must be exactly 40 lowercase hex digits.
//!    An empty or any other value fails the build. Uppercase is refused, not folded, because git
//!    prints lowercase and a mixed-case value would name the same commit two ways.
//! 2. Otherwise `git rev-parse HEAD` in the package directory, with no network. This works in a
//!    git worktree, where `.git` is a file.
//! 3. Otherwise the literal `unknown`, so a build with no git and no variable still succeeds. With
//!    `LEMNOS_REQUIRE_SOURCE_REV=1` set, that case fails the build instead.
//!
//! No dirty marker is added. The marker would depend on the state of the working tree rather than
//! on the commit, and the tree is not tracked by the rerun triggers, so the same source could give
//! different bytes. A build from a dirty tree reports the commit it was made on.
//!
//! Reruns: the build script asks cargo to rerun only when `LEMNOS_SOURCE_REV` or
//! `LEMNOS_REQUIRE_SOURCE_REV` changes, or when a git file that moves with HEAD changes: the
//! worktree's HEAD, the ref it points at and `packed-refs`, both under the common git directory.
//! A file that does not exist is not watched, since cargo would then rerun on every build.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The variable an image builder sets to the locked commit.
pub const SOURCE_REV_VAR: &str = "LEMNOS_SOURCE_REV";
/// Set to `1` by an image builder: a build with no commit from either source then fails.
pub const REQUIRE_VAR: &str = "LEMNOS_REQUIRE_SOURCE_REV";
/// The commit's literal when no source is known.
pub const UNKNOWN: &str = "unknown";

/// Whether `text` is exactly 40 lowercase hex digits.
pub fn is_full_rev(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The commit the build uses, decided from what was found. Pure: no environment, no git.
///
/// * `env`: the value of `LEMNOS_SOURCE_REV`, `None` when unset.
/// * `git`: the commit `git rev-parse HEAD` gave, `None` when git was not usable.
/// * `strict`: whether `LEMNOS_REQUIRE_SOURCE_REV=1` was set.
pub fn decide(env: Option<&str>, git: Option<&str>, strict: bool) -> Result<String, String> {
    if let Some(value) = env {
        if is_full_rev(value) {
            return Ok(value.to_string());
        }
        return Err(format!(
            "{SOURCE_REV_VAR} must be a full 40-character lowercase commit, got {value:?}"
        ));
    }
    if let Some(rev) = git.filter(|rev| is_full_rev(rev)) {
        return Ok(rev.to_string());
    }
    if strict {
        return Err(format!(
            "{REQUIRE_VAR}=1 but no source commit: set {SOURCE_REV_VAR} to a 40-character \
             commit, or build from a git checkout"
        ));
    }
    Ok(UNKNOWN.to_string())
}

/// Parses the strict flag: only `1` is strict. Any other value, or none, is not.
pub fn strict_from(value: Option<&str>) -> bool {
    value == Some("1")
}

/// `git rev-parse <args>` in `dir`, trimmed, or `None` when git fails or is absent.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some(text.trim().to_string())
}

/// The git directory of `dir`, made absolute: git may print a path relative to `dir`.
fn resolve(dir: &Path, text: &str) -> PathBuf {
    let path = Path::new(text);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        dir.join(path)
    }
}

/// The commit `HEAD` names in `dir`, when `dir` is a checkout of this crate.
///
/// Git walks up from `dir`, so a copy extracted inside some other repository (a tarball unpacked
/// under an image builder's checkout) would get that repository's commit. Only a repository that
/// tracks this crate's own `Cargo.toml` counts; anything else is "no git".
pub fn git_head(dir: &Path) -> Option<String> {
    git(dir, &["ls-files", "--error-unmatch", "Cargo.toml"])?;
    git(dir, &["rev-parse", "HEAD"])
}

/// The files whose change means HEAD moved, for cargo to watch. Missing files are left out.
pub fn watch_paths(dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let Some(git_dir) = git(dir, &["rev-parse", "--git-dir"]).map(|d| resolve(dir, &d)) else {
        return paths;
    };
    let common = git(dir, &["rev-parse", "--git-common-dir"])
        .map(|d| resolve(dir, &d))
        .unwrap_or_else(|| git_dir.clone());
    let head = git_dir.join("HEAD");
    if let Ok(text) = std::fs::read_to_string(&head) {
        paths.push(head);
        if let Some(reference) = text.trim().strip_prefix("ref: ") {
            paths.push(common.join(reference));
        }
    }
    paths.push(common.join("packed-refs"));
    paths.retain(|path| path.exists());
    paths
}

/// One line for cargo, on standard output (which cargo reads for a build script's directives).
fn directive(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// Prints the `cargo:` lines for a build script of package `package` version `version`, in
/// directory `manifest_dir` (the package directory, `CARGO_MANIFEST_DIR`). Panics on a bad source,
/// which fails the build with the message.
pub fn emit(package: &str, version: &str, manifest_dir: &Path) {
    directive(&format!("cargo:rerun-if-env-changed={SOURCE_REV_VAR}"));
    directive(&format!("cargo:rerun-if-env-changed={REQUIRE_VAR}"));
    let env = std::env::var(SOURCE_REV_VAR).ok();
    let strict = strict_from(std::env::var(REQUIRE_VAR).ok().as_deref());
    let head = git_head(manifest_dir);
    let rev = decide(env.as_deref(), head.as_deref(), strict).unwrap_or_else(|error| {
        panic!("{error}");
    });
    // Only watched when git gave the commit: with an env value, HEAD does not matter.
    if env.is_none() && head.is_some() {
        for path in watch_paths(manifest_dir) {
            directive(&format!("cargo:rerun-if-changed={}", path.display()));
        }
    }
    directive(&format!("cargo:rustc-env=LEMNOS_BUILT_REV={rev}"));
    directive(&format!(
        "cargo:rustc-env=LEMNOS_VERSION_LINE={package} {version} ({rev})"
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    const REV: &str = "cef3018e0123456789abcdef0123456789abcdef";

    #[test]
    fn full_rev_is_forty_lowercase_hex() {
        assert!(is_full_rev(REV));
        assert!(!is_full_rev(&REV[..39]));
        assert!(!is_full_rev(&format!("{REV}0")));
        assert!(!is_full_rev(&REV.to_uppercase()));
        assert!(!is_full_rev(&format!("{}g", &REV[..39])));
        assert!(!is_full_rev(" cef3018e0123456789abcdef0123456789abcdef"));
        assert!(!is_full_rev(""));
    }

    #[test]
    fn env_wins_over_git() {
        let other = "0000000000000000000000000000000000000001";
        assert_eq!(decide(Some(REV), Some(other), false).unwrap(), REV);
    }

    #[test]
    fn bad_env_fails_even_with_git_or_not_strict() {
        for bad in [
            "",
            "short",
            "CEF3018E0123456789ABCDEF0123456789ABCDEF",
            "zz",
        ] {
            let error = decide(Some(bad), Some(REV), false).unwrap_err();
            assert!(error.contains(SOURCE_REV_VAR), "{error}");
        }
    }

    #[test]
    fn git_used_without_env() {
        assert_eq!(decide(None, Some(REV), false).unwrap(), REV);
        assert_eq!(decide(None, Some(REV), true).unwrap(), REV);
    }

    #[test]
    fn strict_with_nothing_available_is_an_error() {
        let error = decide(None, None, true).unwrap_err();
        assert!(error.contains(REQUIRE_VAR), "{error}");
        // A git answer that is not a full commit counts as nothing available.
        assert!(decide(None, Some("unknown"), true).is_err());
    }

    #[test]
    fn strict_with_env_is_ok() {
        assert_eq!(decide(Some(REV), None, true).unwrap(), REV);
    }

    #[test]
    fn not_strict_with_nothing_available_is_unknown() {
        assert_eq!(decide(None, None, false).unwrap(), UNKNOWN);
    }

    #[test]
    fn only_one_is_strict() {
        assert!(strict_from(Some("1")));
        assert!(!strict_from(Some("0")));
        assert!(!strict_from(Some("")));
        assert!(!strict_from(None));
    }

    /// Runs git in `dir` with fixed identity and dates, and no global or system configuration.
    fn run_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Removes its directory when the test ends, whether it passed or not.
    struct Cleanup(PathBuf);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A copy of the crate inside another repository gets no commit; once the crate's
    /// `Cargo.toml` is committed in its own right, the commit is its own.
    #[test]
    fn copy_inside_another_repository_has_no_git_commit() {
        // `std::env::temp_dir` reads TMPDIR, which the build wrapper points at its own directory.
        let root =
            std::env::temp_dir().join(format!("lemnos-source-rev-{}-copy", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _cleanup = Cleanup(root.clone());
        let copy = root.join("inner");
        std::fs::create_dir_all(&copy).unwrap();

        run_git(&root, &["init", "-q"]);
        std::fs::write(root.join("README"), "the enclosing repository\n").unwrap();
        run_git(&root, &["add", "README"]);
        run_git(&root, &["commit", "-q", "-m", "outer"]);
        let outer = run_git(&root, &["rev-parse", "HEAD"]);

        // Untracked: git finds the enclosing repository, which must not be used.
        std::fs::write(copy.join("Cargo.toml"), "[package]\nname = \"copy\"\n").unwrap();
        assert_eq!(
            git_head(&copy),
            None,
            "an untracked copy must not take the outer commit"
        );

        // Tracked: the copy's own manifest is in the repository, so the commit is accepted.
        run_git(&root, &["add", "inner/Cargo.toml"]);
        run_git(&root, &["commit", "-q", "-m", "inner"]);
        let inner = run_git(&root, &["rev-parse", "HEAD"]);
        assert_ne!(inner, outer);
        assert_eq!(git_head(&copy).as_deref(), Some(inner.as_str()));
    }
}
