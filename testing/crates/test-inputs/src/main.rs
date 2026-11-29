//! `lemnos-test-inputs <test program> [arguments...]`: see the library's documentation.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use lemnos_linux_sys::landlock::ReadRuleset;
use lemnos_test_inputs::{allowed_for, list_dir, outside, package_of};

fn env(name: &str) -> Result<String, String> {
    std::env::var(name).map_err(|_| format!("{name} is not set"))
}

fn confine() -> Result<Vec<String>, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        return Err("usage: lemnos-test-inputs <test program> [arguments...]".into());
    }
    let repo = PathBuf::from(env("LEMNOS_TEST_REPO")?);
    let list = env("LEMNOS_TEST_INPUTS")?;
    let id = env("NEXTEST_BINARY_ID")?;
    let package = package_of(&id);
    let text = std::fs::read_to_string(&list).map_err(|e| format!("{list}: {e}"))?;
    let inside = allowed_for(&text, package)?;
    let rules = ReadRuleset::new().map_err(|e| format!("Landlock is not available: {e}"))?;
    let outer =
        outside(&repo, &list_dir).map_err(|e| format!("listing the way to the repository: {e}"))?;
    for path in outer.iter().chain(&inside) {
        match rules.allow(path) {
            Ok(()) => {}
            // A dangling link or an entry gone since the listing: nothing there to read.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("allowing {}: {e}", path.display())),
        }
    }
    rules
        .restrict_self()
        .map_err(|e| format!("applying the ruleset: {e}"))?;
    Ok(args)
}

fn main() -> ExitCode {
    let args = match confine() {
        Ok(args) => args,
        Err(why) => {
            eprintln!("lemnos-test-inputs: {why}");
            return ExitCode::from(2);
        }
    };
    let error = Command::new(Path::new(&args[0])).args(&args[1..]).exec();
    eprintln!("lemnos-test-inputs: running {}: {error}", args[0]);
    ExitCode::from(2)
}
