//! The initramfs program's first log line carries the source commit. slot-init is PID 1 and boots
//! the board when run, so the test does not run it: it checks the built binary carries the line the
//! build made, which is the string its first `log` call writes.

#[test]
fn built_binary_carries_the_version_line() {
    let line = format!(
        "lemnos-slot-init {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("LEMNOS_BUILT_REV")
    );
    let bytes = std::fs::read(env!("CARGO_BIN_EXE_lemnos-slot-init")).unwrap();
    assert!(
        bytes.windows(line.len()).any(|w| w == line.as_bytes()),
        "{line} is not in the binary"
    );
}
