//! `lemnos-mag-fit [--device ID] [--force] CAPTURE`: a magnetometer fit from a rotation capture,
//! printed as the device's settings.
//!
//! CAPTURE has one sample a line; the last three numbers on a line are x, y and z, in tesla (as
//! `lemnos-ctl read` gives them) or in µT (any line with a value over 0.01 says µT). Anything
//! else on the line (a timestamp, a name) is skipped, as is a line with fewer than three
//! numbers. A sample the same as the one before is the chip's last sample read again, and is
//! counted once.
//!
//! On a fit good enough to use it prints a unit settings file with a `[devices.ID]` table
//! (`docs/boards.md`, "Unit settings") and exits 0: `mode = "9axis"` and the nine fit keys, so
//! the file turns 9-axis on for a board file that runs 6-axis until its unit is fitted. The
//! fit's own lines start with `#`. On one that is not it says why and exits 1,
//! printing the table only with `--force`; a capture no ellipsoid fits, or one from a board that
//! was not turned, exits 1 too. Bad arguments or an unreadable file exit 2.

#![allow(clippy::print_stdout)] // a command-line tool: its output is its answer

use lemnos_linux_sys::stderr;
use std::process::ExitCode;

use lemnos_mag_fit::{Accumulator, Rules, Sample};

fn samples(text: &str) -> Vec<Sample> {
    let mut out: Vec<Sample> = Vec::new();
    for line in text.lines() {
        let numbers: Vec<f64> = line
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter_map(|t| t.parse::<f64>().ok())
            .collect();
        let [.., x, y, z] = numbers[..] else {
            continue;
        };
        let sample = [x, y, z];
        if out.last() != Some(&sample) {
            out.push(sample);
        }
    }
    // Tesla unless any value is past what a field in tesla could be.
    let tesla = out
        .iter()
        .flatten()
        .all(|v| !v.is_finite() || v.abs() < 0.01);
    if tesla {
        for s in &mut out {
            *s = s.map(|v| v * 1e6);
        }
    }
    out
}

fn run(args: &[String]) -> Result<bool, String> {
    let mut device = "orientation".to_string();
    let mut force = false;
    let mut path = None;
    let mut rest = args.iter();
    while let Some(a) = rest.next() {
        match a.as_str() {
            "--device" => device = rest.next().ok_or("--device needs an id")?.clone(),
            "--force" => force = true,
            _ if path.is_none() && !a.starts_with("--") => path = Some(a.clone()),
            _ => {
                return Err(format!(
                    "{a:?}: usage: lemnos-mag-fit [--device ID] [--force] CAPTURE"
                ));
            }
        }
    }
    let path = path.ok_or("usage: lemnos-mag-fit [--device ID] [--force] CAPTURE")?;
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let samples = samples(&text);
    let finite: Vec<&Sample> = samples
        .iter()
        .filter(|s| s.iter().all(|v| v.is_finite()))
        .collect();
    if finite.is_empty() {
        return Err(format!("{path}: no samples"));
    }
    // The capture's mean is inside the ellipsoid when the board was turned all round.
    let n = finite.len() as f64;
    let mean = [0, 1, 2].map(|i| finite.iter().map(|s| s[i]).sum::<f64>() / n);
    // A still board's samples sit within its noise of one point.
    let reach = finite
        .iter()
        .map(|s| (0..3).map(|i| (s[i] - mean[i]).powi(2)).sum::<f64>().sqrt())
        .fold(0.0f64, f64::max);
    if reach < 10.0 {
        stderr::line(&format!(
            "refused: the field moved at most {reach:.1} µT from its mean: the board was not turned"
        ));
        return Ok(false);
    }
    let mut acc = Accumulator::new(mean, 50.0);
    for s in &samples {
        acc.add(*s);
    }
    let fit = match acc.fit() {
        Ok(fit) => fit,
        Err(e) => {
            stderr::line(&format!("refused: {e}"));
            return Ok(false);
        }
    };
    let quality = fit.quality(samples.iter().copied());
    let verdict = fit.check(&quality, &Rules::default());
    println!(
        "# lemnos-mag-fit {path}: {} samples, field {:.2} µT, spread {:.2}%, semi-axes {:.2} {:.2} {:.2} µT",
        quality.samples,
        fit.field_ut,
        quality.spread * 100.0,
        fit.axes_ut[0],
        fit.axes_ut[1],
        fit.axes_ut[2]
    );
    if let Err(why) = &verdict {
        stderr::line(&format!("refused: {why}"));
        if !force {
            return Ok(false);
        }
        println!("# refused, printed because of --force: {why}");
    }
    println!("format = \"lemnos.unit-settings\"\nschema_version = 1\n");
    println!("[devices.{device}]");
    // The fit is what 9-axis needs; a board file that runs 6-axis until a unit is fitted gets
    // its 9-axis here. A refused fit printed with --force leaves the choice to the reader.
    if verdict.is_ok() {
        println!("mode = \"9axis\"");
    } else {
        println!("# mode = \"9axis\"   # a refused fit: set it only if you mean to use it");
    }
    for (name, value) in fit.settings() {
        println!("{name} = {value:.6}");
    }
    Ok(verdict.is_ok())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            stderr::line(&format!("lemnos-mag-fit: {e}"));
            ExitCode::from(2)
        }
    }
}
