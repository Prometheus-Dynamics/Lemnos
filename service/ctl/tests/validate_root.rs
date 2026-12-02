//! `lemnos-ctl validate --root DIR`: live checks read `/dev`, `/proc/device-tree` and `/sys`
//! under `DIR` rather than the host machine's `/`.

#[path = "support/scratch.rs"]
mod scratch;
use scratch::Scratch;
use std::fs;
use std::path::PathBuf;

fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[test]
fn validate_with_root_checks_synthetic_tree_under_root() {
    let root = Scratch(
        std::env::temp_dir().join(format!("lemnos-ctl-validate-root-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&*root);
    fs::create_dir_all(&*root).unwrap();

    // Minimal board on bcm2712-rp1 declaring i2c0.
    let board = root.join("board.toml");
    fs::write(
        &board,
        "format = \"lemnos.board\"\n\
         schema_version = 1\n\
         [board]\n\
         id = \"test-root\"\n\
         soc = \"bcm2712-rp1\"\n\
         [[hardware]]\n\
         controller = \"i2c0\"\n",
    )
    .unwrap();

    let socs = repo().join("socs");
    let run = |r: &std::path::Path| -> Result<String, String> {
        let args: Vec<String> = [
            "validate",
            "--socs",
            socs.to_str().unwrap(),
            "--root",
            r.to_str().unwrap(),
            board.to_str().unwrap(),
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let mut out = Vec::new();
        lemnos_ctl::run(&args, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    };

    // 1. Empty root: DT node absent -> live problem.
    let empty_root = root.join("empty-root");
    fs::create_dir_all(&empty_root).unwrap();
    let err = run(&empty_root).unwrap_err();
    assert!(err.contains("problems with the live system"), "{err}");

    // 2. Disabled DT node under root -> live problem.
    let ok_root = root.join("ok-root");
    let dt_i2c = ok_root.join("proc/device-tree/axi/pcie@1000120000/rp1/i2c@70000");
    fs::create_dir_all(&dt_i2c).unwrap();
    fs::write(dt_i2c.join("status"), b"disabled\0").unwrap();
    let err = run(&ok_root).unwrap_err();
    assert!(err.contains("problems with the live system"), "{err}");

    // 3. Enabled DT node under root -> passes cleanly.
    fs::write(dt_i2c.join("status"), b"okay\0").unwrap();
    let ok = run(&ok_root).unwrap();
    assert!(ok.contains("board \"test-root\""), "{ok}");
}
