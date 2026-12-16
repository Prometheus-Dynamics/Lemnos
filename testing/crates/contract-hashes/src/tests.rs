use super::entries;
use std::path::Path;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("the repository root")
}

/// The hash lines of `docs/contracts.md` are exactly these, in this order. When a contract's base
/// moves, the doc moves with it: `cargo run -q -p lemnos-contract-hashes` prints the lines.
#[test]
fn the_doc_records_every_base_hash() {
    let doc = std::fs::read_to_string(root().join("docs/contracts.md")).expect("docs/contracts.md");
    let recorded: Vec<&str> = doc
        .lines()
        .filter(|line| line.contains(" base hash: "))
        .collect();
    let lines: Vec<String> = entries().iter().map(super::Entry::line).collect();
    assert_eq!(
        recorded,
        lines,
        "docs/contracts.md is not this build's; its lines are:\n{}",
        lines.join("\n\n")
    );
}

/// Every crate under `contracts/` with a `#[contract]` trait is a dependency here, so in the doc.
#[test]
fn every_contract_crate_is_listed() {
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let mut missing = Vec::new();
    for dir in std::fs::read_dir(root().join("contracts")).unwrap() {
        let dir = dir.unwrap().path();
        let Ok(cargo) = std::fs::read_to_string(dir.join("Cargo.toml")) else {
            continue;
        };
        let has_contract = walk(&dir.join("src")).iter().any(|source| {
            source
                .lines()
                .any(|l| l.trim_start().starts_with("#[contract"))
        });
        let name = cargo
            .lines()
            .find_map(|l| l.strip_prefix("name = \""))
            .and_then(|l| l.strip_suffix('"'))
            .unwrap()
            .to_owned();
        if has_contract && !manifest.contains(&format!("\n{name} = ")) {
            missing.push(name);
        }
    }
    assert!(missing.is_empty(), "not listed: {missing:?}");
}

/// The tags are unique: two contracts with one tag would make the doc ambiguous.
#[test]
fn every_tag_is_one_contract() {
    let all = entries();
    for pair in all.windows(2) {
        assert_ne!(pair[0].tag, pair[1].tag);
    }
}

fn walk(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(read) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(std::fs::read_to_string(&path).unwrap_or_default());
        }
    }
    out
}
