use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use super::*;

#[test]
fn the_package_is_the_binary_ids_first_part() {
    assert_eq!(package_of("lemnos-core"), "lemnos-core");
    assert_eq!(package_of("lemnos-host::end_across_restart"), "lemnos-host");
    assert_eq!(package_of("lemnosd::bin/lemnosd"), "lemnosd");
}

#[test]
fn a_package_reads_only_its_own_lines_and_one_with_none_is_refused() {
    let text = "a\t/r/a\nb\t/r/b\na\t/r/socs\n";
    assert_eq!(
        allowed_for(text, "a").unwrap(),
        [PathBuf::from("/r/a"), PathBuf::from("/r/socs")]
    );
    assert!(
        allowed_for(text, "c")
            .unwrap_err()
            .contains("no inputs listed for package c")
    );
    assert!(allowed_for("a /r/a\n", "a").unwrap_err().contains("line 1"));
}

#[test]
fn outside_the_repository_every_entry_stays_readable_but_the_way_in() {
    let tree: BTreeMap<&str, Vec<&str>> = [
        ("/", vec!["etc", "mnt", "usr"]),
        ("/mnt", vec!["disk", "other"]),
        ("/mnt/disk", vec!["repo", "repo-2", "target"]),
    ]
    .into_iter()
    .collect();
    let list = |dir: &Path| -> io::Result<Vec<String>> {
        tree.get(dir.to_str().unwrap())
            .map(|v| v.iter().map(|s| (*s).to_string()).collect())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
    };
    let out = outside(Path::new("/mnt/disk/repo"), &list).unwrap();
    let want: Vec<PathBuf> = [
        "/etc",
        "/usr",
        "/mnt/other",
        "/mnt/disk/repo-2",
        "/mnt/disk/target",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    assert_eq!(out, want);
    assert!(outside(Path::new("repo"), &list).is_err());
}
