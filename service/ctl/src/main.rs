use std::io::Write;
use std::process::ExitCode;

/// The version line: the package version and the Lemnos source commit this binary was built from.
const VERSION_LINE: &str = env!("LEMNOS_VERSION_LINE");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && args[0] == "--version" {
        let _ = writeln!(std::io::stdout(), "{VERSION_LINE}");
        return ExitCode::SUCCESS;
    }
    match lemnos_ctl::run(&args, &mut std::io::stdout()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "{message}");
            ExitCode::FAILURE
        }
    }
}
