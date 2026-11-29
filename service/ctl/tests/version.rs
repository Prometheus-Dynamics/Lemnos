//! `lemnos-ctl --version` prints the package version and the source commit the build embedded.

use std::process::Command;

#[test]
fn version_flag_prints_the_commit() {
    let out = Command::new(env!("CARGO_BIN_EXE_lemnos-ctl"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!(
            "lemnos-ctl {} ({})\n",
            env!("CARGO_PKG_VERSION"),
            env!("LEMNOS_BUILT_REV")
        )
    );
}
