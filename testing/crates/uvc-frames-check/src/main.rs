//! `lemnos-uvc-frames-check`: reads a camera's `frames` through `lemnosd`'s socket and checks them.
//!
//! ```text
//! lemnos-uvc-frames-check --socket PATH --device NAME --seconds N [--expect frames|none]
//!                  [--frame-bytes N] [--sample-dir DIR]
//! ```
//!
//! Prints the counts and `result ok`, or `result FAIL: reason`, and exits 0 only on ok. A device
//! that is not running, or a stream it refuses, fails with the reason the service gives.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use lemnos_client::Client;
use lemnos_uvc_frames_check::{ClientSource, Expect, Options, Report, check, print};

/// The usage line goes to standard error by design.
#[allow(clippy::print_stderr)]
fn usage() -> ExitCode {
    eprintln!(
        "usage: lemnos-uvc-frames-check --socket PATH --device NAME --seconds N [--expect frames|none] \
         [--frame-bytes N] [--sample-dir DIR]"
    );
    ExitCode::from(2)
}

fn fail(reason: &str) -> ExitCode {
    let report = Report {
        failure: Some(reason.to_string()),
        ..Report::default()
    };
    print(&report);
    ExitCode::from(1)
}

fn main() -> ExitCode {
    let mut socket = None;
    let mut device = None;
    let mut seconds = None;
    let mut expect = Expect::Frames;
    let mut frame_bytes = None;
    let mut sample_dir = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let value = args.next();
        match (arg.as_str(), value) {
            ("--socket", Some(v)) => socket = Some(PathBuf::from(v)),
            ("--device", Some(v)) => device = Some(v),
            ("--seconds", Some(v)) => seconds = v.parse::<u64>().ok(),
            ("--expect", Some(v)) => {
                expect = match v.as_str() {
                    "frames" => Expect::Frames,
                    "none" => Expect::NoFrames,
                    _ => return usage(),
                }
            }
            ("--frame-bytes", Some(v)) => frame_bytes = v.parse::<usize>().ok(),
            ("--sample-dir", Some(v)) => sample_dir = Some(PathBuf::from(v)),
            _ => return usage(),
        }
    }
    let (Some(socket), Some(device), Some(seconds)) = (socket, device, seconds) else {
        return usage();
    };
    let client = match Client::connect(&socket, "uvc-frames-check") {
        Ok(client) => client,
        Err(e) => return fail(&format!("connect {}: {e}", socket.display())),
    };
    let index = match client.list() {
        Ok(list) => match list.iter().find(|d| d.name == device) {
            Some(entry) => entry.index,
            None => return fail(&format!("no device named {device}")),
        },
        Err(e) => return fail(&format!("list: {e}")),
    };
    let mut source = match ClientSource::open(&client, index) {
        Ok(source) => source,
        Err(reason) => return fail(&reason),
    };
    let opts = Options {
        duration: Duration::from_secs(seconds),
        expect,
        frame_bytes,
        sample_dir,
    };
    let (report, _) = check(&mut source, &opts);
    print(&report);
    if report.failure.is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
