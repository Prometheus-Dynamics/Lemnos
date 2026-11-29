//! Embeds the Lemnos source commit in this binary (see `engine/source-rev`).

use std::path::Path;

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR");
    lemnos_source_rev::emit(
        &std::env::var("CARGO_PKG_NAME").expect("cargo sets CARGO_PKG_NAME"),
        &std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION"),
        Path::new(&dir),
    );
}
