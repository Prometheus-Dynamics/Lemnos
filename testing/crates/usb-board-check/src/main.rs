//! The USB backend's board run (D11): checks 1 to 8 of `testing/board-runs/D11.md` against one
//! device, named by its sysfs bus-port (for example `1-4`). Prints one line per check and a
//! summary, and exits 1 if a check failed. A skip is printed as a skip, never as a pass.
//!
//! ```text
//! lemnos-usb-board-check [--read-only] [--sys DIR] [--dev DIR] [--iso-endpoint 0xNN]
//!                        [--iso-calls N] [--loopback 0xOUT,0xIN] [--unplug] BUSPORT
//! ```
//!
//! `--read-only` runs enumeration, descriptors and the control-in only. Nothing here unbinds a
//! kernel driver or resets the device. The `stand-in` build adds `--stand-in DIR` (see
//! `standin.rs`) and runs the same checks against a recording usbdevfs stand-in on this machine.

// The program's output is its product.
#![allow(clippy::print_stdout, clippy::print_stderr)]

mod checks;
mod descr;
#[cfg(feature = "stand-in")]
mod standin;

use std::path::PathBuf;
use std::process::ExitCode;

use lemnos_usb::UsbfsHost;

// The counting allocator: check 6 counts the allocations after its first call. Test support only;
// this binary is a board-run tool, not the service.
#[global_allocator]
static ALLOCATOR: lemnos_measure::test_alloc::Counting = lemnos_measure::test_alloc::Counting;

const USAGE: &str = "usage: lemnos-usb-board-check [--read-only] [--sys DIR] [--dev DIR] \
[--iso-endpoint 0xNN] [--iso-calls N] [--loopback 0xOUT,0xIN] [--unplug] BUSPORT";

#[derive(Debug)]
struct Options {
    read_only: bool,
    sys_root: PathBuf,
    dev_root: PathBuf,
    busport: String,
    iso_endpoint: Option<u8>,
    iso_calls: u32,
    loopback: Option<(u8, u8)>,
    unplug: bool,
    #[cfg(feature = "stand-in")]
    stand_in: Option<PathBuf>,
    #[cfg(feature = "stand-in")]
    unbound_stream: bool,
}

fn endpoint(text: &str) -> Result<u8, String> {
    let parsed = match text.strip_prefix("0x") {
        Some(hex) => u8::from_str_radix(hex, 16),
        None => text.parse(),
    };
    parsed.map_err(|_| format!("not an endpoint address: {text}"))
}

/// A bus-port name as sysfs spells it: digits, dots and dashes, and not a root hub.
fn bus_port(text: &str) -> Result<String, String> {
    let ok = !text.is_empty()
        && !text.starts_with("usb")
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
        && text.as_bytes()[0].is_ascii_digit();
    if ok {
        Ok(text.to_owned())
    } else {
        Err(format!(
            "not a device's bus-port name: {text:?} (for example 1-4 or 1-1.2)"
        ))
    }
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Options, String> {
    let mut args = args.peekable();
    let mut options = Options {
        read_only: false,
        sys_root: PathBuf::from("/sys/bus/usb/devices"),
        dev_root: PathBuf::from("/dev/bus/usb"),
        busport: String::new(),
        iso_endpoint: None,
        iso_calls: 300,
        loopback: None,
        unplug: false,
        #[cfg(feature = "stand-in")]
        stand_in: None,
        #[cfg(feature = "stand-in")]
        unbound_stream: false,
    };
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--read-only" => options.read_only = true,
            "--unplug" => options.unplug = true,
            "--sys" => options.sys_root = PathBuf::from(value("--sys")?),
            "--dev" => options.dev_root = PathBuf::from(value("--dev")?),
            "--iso-endpoint" => options.iso_endpoint = Some(endpoint(&value("--iso-endpoint")?)?),
            "--iso-calls" => {
                options.iso_calls = value("--iso-calls")?
                    .parse()
                    .map_err(|_| "--iso-calls needs a number".to_owned())?;
            }
            "--loopback" => {
                let pair = value("--loopback")?;
                let (out, input) = pair
                    .split_once(',')
                    .ok_or_else(|| "--loopback needs OUT,IN".to_owned())?;
                options.loopback = Some((endpoint(out)?, endpoint(input)?));
            }
            #[cfg(feature = "stand-in")]
            "--stand-in" => options.stand_in = Some(PathBuf::from(value("--stand-in")?)),
            #[cfg(feature = "stand-in")]
            "--stand-in-free-stream" => options.unbound_stream = true,
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}\n{USAGE}"));
            }
            other => positional.push(other.to_owned()),
        }
    }
    let [busport] = <[String; 1]>::try_from(positional).map_err(|_| USAGE.to_owned())?;
    options.busport = bus_port(&busport)?;
    if options.read_only && options.unplug {
        return Err(
            "--read-only and --unplug do not go together: the unplug needs the stream".to_owned(),
        );
    }
    Ok(options)
}

fn plan(options: &Options, sys_root: PathBuf) -> checks::Plan {
    checks::Plan {
        busport: options.busport.clone(),
        sys_root,
        read_only: options.read_only,
        iso_endpoint: options.iso_endpoint,
        iso_calls: options.iso_calls,
        loopback: options.loopback,
        unplug: options.unplug,
    }
}

/// Prints the lines and the summary. Returns whether any check failed.
fn report(lines: &[checks::Line]) -> bool {
    let (mut ok, mut fail, mut skip) = (0, 0, 0);
    for line in lines {
        let word = match line.status {
            checks::Status::Ok => {
                ok += 1;
                "ok"
            }
            checks::Status::Fail => {
                fail += 1;
                "FAIL"
            }
            checks::Status::Skip => {
                skip += 1;
                "skip"
            }
        };
        println!("{}: {word} {}", line.head, line.text);
    }
    println!("summary: {ok} ok, {fail} FAIL, {skip} skip");
    fail > 0
}

fn main() -> ExitCode {
    let options = match parse_args(std::env::args().skip(1)) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    println!(
        "device {}: {}",
        options.busport,
        if options.read_only {
            "read-only run"
        } else {
            "full run"
        }
    );
    #[cfg(feature = "stand-in")]
    {
        if let Some(root) = options.stand_in.clone() {
            return standin::rehearse(&options, &root);
        }
    }
    let mut host = UsbfsHost::at(&options.sys_root, &options.dev_root);
    let plan = plan(&options, options.sys_root.clone());
    let mut prompt = || {
        println!("unplug the device now: the run waits up to 30 s for it to be Unavailable");
    };
    let lines = checks::run(&mut host, &plan, &mut prompt, &mut || {});
    if report(&lines) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
