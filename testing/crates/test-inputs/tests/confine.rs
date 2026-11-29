//! The launcher itself, on a stand-in repository: a declared input reads, an undeclared one is
//! refused, outside the repository reads as before, and a package with no inputs never runs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("lemnos-test-inputs-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for dir in ["repo/declared", "repo/undeclared", "beside"] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("x"), dir).unwrap();
    }
    root
}

fn run(root: &Path, package: &str, read: &Path) -> (bool, String) {
    let list = root.join("inputs");
    fs::write(
        &list,
        format!("pkg\t{}\n", root.join("repo/declared").display()),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_lemnos-test-inputs"))
        .args(["/bin/cat", read.to_str().unwrap()])
        .env("LEMNOS_TEST_REPO", root.join("repo"))
        .env("LEMNOS_TEST_INPUTS", &list)
        .env("NEXTEST_BINARY_ID", format!("{package}::some_test"))
        .output()
        .unwrap();
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
    )
}

#[test]
fn a_declared_input_reads_and_an_undeclared_one_is_refused() {
    let root = repo("reads");
    let (ok, out) = run(&root, "pkg", &root.join("repo/declared/x"));
    assert!(ok && out.contains("repo/declared"), "declared: {out}");
    let (ok, out) = run(&root, "pkg", &root.join("repo/undeclared/x"));
    assert!(
        !ok && out.contains("Permission denied"),
        "undeclared: {out}"
    );
    let (ok, out) = run(&root, "pkg", &root.join("beside/x"));
    assert!(
        ok && out.contains("beside"),
        "outside the repository: {out}"
    );
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_package_with_no_inputs_listed_is_not_run() {
    let root = repo("none");
    let (ok, out) = run(&root, "other", &root.join("repo/declared/x"));
    assert!(
        !ok && out.contains("no inputs listed for package other"),
        "{out}"
    );
    fs::remove_dir_all(&root).unwrap();
}
