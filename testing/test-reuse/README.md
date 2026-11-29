# Test reuse

The gate's workspace tests run only for the packages whose inputs changed since their tests last
passed (`scripts/test-reuse.py`). Nothing is skipped: a package's result is reused only under a key
that covers everything its tests can read, and a read the key does not cover is refused.

- **The key** of a package: cargo's configuration files and the build environment, the toolchain
  and cargo-nextest's version, the reuse machinery itself (this directory, the script, the launcher,
  `testing/test-inputs.toml`), every file of every workspace package its tests build from (normal,
  build and its own dev-dependencies), and every file under the paths it declares in
  `testing/test-inputs.toml`.
- **Runs.** `cargo nextest run --config-file testing/test-reuse/nextest.toml` wraps every test
  process in `lemnos-test-inputs` (`testing/crates/test-inputs`). Under Landlock, the process and
  everything it starts can read inside the repository only the package's key paths. Outside the
  repository, reads are unchanged. A test that reads an undeclared input fails with
  `Permission denied`, and its package's entry has to name the input.
- **Builds.** A build that reads a repository file outside its package's key paths (an
  `include_str!` of a board file, say) fails the gate by name: `test-reuse.py compiled` reads the
  builds' dep-info.
- **Records.** When every selected test passes, each selected package's key is recorded under
  `<target>/test-reuse/<package>/<key>`. A missing record only costs a run.
