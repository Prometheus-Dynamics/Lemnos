//! The gate's test launcher, as cargo-nextest's wrapper for every test process.
//!
//! A test's result is kept under a key made of what its crate's tests can read: the packages they
//! build from and the repository paths their crate declares (`testing/test-inputs.toml`). The key
//! is only as good as that list, so the launcher makes the list the truth: it applies a Landlock
//! ruleset under which the test process, and everything it starts, can read inside the repository
//! only those paths. Outside the repository nothing changes. A read of an undeclared input fails
//! the test, and the crate's entry has to name it.
//!
//! ```text
//! lemnos-test-inputs <test program> [arguments...]
//! ```
//!
//! `LEMNOS_TEST_REPO` is the repository's root; `LEMNOS_TEST_INPUTS` names a file of
//! `<package>\t<absolute path>` lines, the paths each package's tests may read (the gate writes
//! it); `NEXTEST_BINARY_ID` (set by cargo-nextest) names the package. A package with no line is an
//! error: a test is never run unconfined by mistake.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

/// The package a cargo-nextest binary id names: `pkg`, `pkg::bin/name` or `pkg::test`.
pub fn package_of(binary_id: &str) -> &str {
    binary_id.split("::").next().unwrap_or(binary_id)
}

/// The paths `package` may read, from the gate's file of `<package>\t<path>` lines.
///
/// # Errors
///
/// A line that is not two fields, or no line for the package.
pub fn allowed_for(text: &str, package: &str) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        let Some((name, path)) = line.split_once('\t') else {
            return Err(format!(
                "line {}: expected <package>\\t<path>: {line:?}",
                n + 1
            ));
        };
        if name == package {
            out.push(PathBuf::from(path));
        }
    }
    if out.is_empty() {
        return Err(format!("no inputs listed for package {package}"));
    }
    Ok(out)
}

/// Everything outside `repo` that must stay readable: at each directory from `/` down to the
/// repository's parent, every entry but the one leading to the repository. `list` reads a
/// directory's entry names (`fs::read_dir` in the launcher; a stand-in in the tests).
///
/// # Errors
///
/// `repo` is not absolute, or a directory on the way can't be listed.
pub fn outside(
    repo: &Path,
    list: &dyn Fn(&Path) -> io::Result<Vec<String>>,
) -> io::Result<Vec<PathBuf>> {
    if !repo.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the repository path {} is not absolute", repo.display()),
        ));
    }
    let names: Vec<String> = repo
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    let mut at = PathBuf::from("/");
    let mut out = Vec::new();
    for name in &names {
        let entries: BTreeSet<String> = list(&at)?.into_iter().collect();
        for entry in entries.iter().filter(|e| *e != name) {
            out.push(at.join(entry));
        }
        at.push(name);
    }
    Ok(out)
}

/// The entry names of a directory.
///
/// # Errors
///
/// The directory can't be read.
pub fn list_dir(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

#[cfg(test)]
mod tests;
