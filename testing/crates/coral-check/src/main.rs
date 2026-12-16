//! `lemnos-coral-check`: the USB Edge TPU on a board, through Lemnos's own drivers.
//!
//! - `frame MODEL`: frames an Edge TPU `.tflite` for `npu/1` and prints what the program holds.
//!   Runs anywhere; touches no device.
//! - `run FIRMWARE MODEL IMAGE LABELS [RUNS]`: on a board with the accelerator plugged in, loads
//!   the firmware through `coral-loader` if the boot ROM is there, binds `coral-edgetpu` to the
//!   runtime device, runs the model on the image `RUNS` times (default 10), and prints the top
//!   five labels and the times. The same answer every run, and the times, are the evidence.
//!
//! See `testing/board-runs/CORAL-EDGETPU.md` for the board run.

#![allow(clippy::print_stdout, clippy::print_stderr)] // a board tool: its output is the evidence

mod board;
mod image;

use lemnos_coral_edgetpu_frame::{Framed, custom_options, frame};

use std::process::ExitCode;

use lemnos_driver_coral_edgetpu::program::{Program, Step};

fn frame_model(model: &[u8]) -> Result<Framed, String> {
    let options = custom_options(model).map_err(|e| e.to_string())?;
    frame(options).map_err(|e| e.to_string())
}

fn frame_cmd(path: &str) -> Result<(), String> {
    let model = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    let framed = frame_model(&model)?;
    let program = Program::load(&framed.program).map_err(|e| format!("framing refused: {e:?}"))?;
    let h = program.header;
    println!(
        "program {} bytes: slots {}, chunks {}, relocations {}, cache steps {}, steps {}, body {}, scratch {}, token {:#x}",
        framed.program.len(),
        h.slots,
        h.chunks,
        h.relocations,
        h.cache_steps,
        h.steps,
        h.body,
        h.scratch,
        h.cache_token
    );
    for (i, t) in framed.slots.iter().enumerate() {
        println!(
            "slot {i}: {:?} {:?} {} bytes {:?} zero {} scale {}",
            t.direction, t.name, t.bytes, t.dims, t.zero_point, t.scale
        );
    }
    for (i, s) in program.steps.iter().enumerate() {
        let part = if i < h.cache_steps as usize {
            "cache"
        } else {
            "run"
        };
        match s {
            Step::Instructions { chunk } => {
                println!(
                    "{part} {i}: instructions chunk {chunk} ({} bytes)",
                    program.chunk(*chunk).len()
                );
            }
            other => println!("{part} {i}: {other:?}"),
        }
    }
    Ok(())
}

fn run_cmd(args: &[String]) -> Result<(), String> {
    let [firmware, model, image, labels] = &args[..4] else {
        return Err("run FIRMWARE MODEL IMAGE LABELS [RUNS]".into());
    };
    let runs: u32 = match args.get(4) {
        Some(n) => n.parse().map_err(|_| "RUNS is a number")?,
        None => 10,
    };
    let start = std::time::Instant::now();
    let model = std::fs::read(model).map_err(|e| format!("{model}: {e}"))?;
    let framed = frame_model(&model)?;
    let (_, input_layer) = framed.inputs().next().ok_or("the model has no input")?;
    let [h, w, c] = input_layer.dims;
    if c != 3 || input_layer.bytes as i32 != h * w * c {
        return Err(format!("input {:?} is not one RGB image", input_layer.dims));
    }
    let image = std::fs::read(image).map_err(|e| format!("{image}: {e}"))?;
    let input = image::bmp_rgb(&image, w as usize, h as usize)?;
    let labels = std::fs::read_to_string(labels).map_err(|e| format!("{labels}: {e}"))?;
    let labels: Vec<&str> = labels.lines().collect();

    let mut host = lemnos_usb::UsbfsHost::new();
    let info = board::load_firmware(&mut host, firmware, start)?;
    let runs = board::infer(&mut host, &info, &framed, &input, runs, start)?;

    let (_, out) = framed.outputs().next().ok_or("the model has no output")?;
    let classes = out.dims.iter().product::<i32>().max(1) as usize;
    let first = &runs.outputs[0];
    let mut ranked: Vec<(usize, u8)> = first[..classes.min(first.len())]
        .iter()
        .copied()
        .enumerate()
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    for (class, q) in ranked.iter().take(5) {
        let score = (f32::from(*q) - out.zero_point as f32) * out.scale;
        println!(
            "  {class:4} {score:.4} {}",
            labels.get(*class).unwrap_or(&"?")
        );
    }
    let same = runs.outputs.iter().all(|o| o == first);
    println!("{} runs, every output the same: {same}", runs.outputs.len());
    let times: Vec<String> = runs
        .times_us
        .iter()
        .map(|t| format!("{:.2}", *t as f64 / 1000.0))
        .collect();
    println!(
        "run times (ms, post to completion; the first sends the parameters): {}",
        times.join(" ")
    );
    if !same {
        return Err("the outputs differ between runs".into());
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let result = match args.get(1).map(String::as_str) {
        Some("frame") if args.len() == 3 => frame_cmd(&args[2]),
        Some("run") if args.len() >= 6 => run_cmd(&args[2..]),
        _ => Err(
            "usage: lemnos-coral-check frame MODEL | run FIRMWARE MODEL IMAGE LABELS [RUNS]".into(),
        ),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
