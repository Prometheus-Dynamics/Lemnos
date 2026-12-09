//! The board run: the boot ROM takes its firmware through `coral-loader`, the accelerator comes
//! back as its runtime device, and `coral-edgetpu` runs the framed model on it once, through the
//! `npu/1` methods and a job on its stream, with the drivers' own code over usbfs.

use std::time::{Duration, Instant};

use lemnos_contract_npu::{JOB_BYTES, Npu, RESULT_BYTES, RunJob, RunResult, RunStatus};
use lemnos_core::{
    Config, ConfigValue, Decode, Encode, Held, Lifecycle, Reader, UsbDeviceHandle, Writer,
};
use lemnos_driver_coral_edgetpu::driver::{CoralEdgeTpu, CoralEdgeTpuNeeds};
use lemnos_driver_coral_loader::{CoralLoader, CoralLoaderNeeds};
use lemnos_hal::UsbHost;
use lemnos_hal::blocks::{UsbDeviceId, UsbDeviceInfo, UsbSpeed};
use lemnos_hal::mock::MockStream;
use lemnos_usb::UsbfsHost;

use lemnos_coral_edgetpu_frame::Framed;

/// The boot ROM's identity, and the runtime device's after the firmware.
pub const BOOT: (u16, u16) = (0x1a6e, 0x089a);
pub const RUNTIME: (u16, u16) = (0x18d1, 0x9302);

const BUFFERS: u32 = 4;
const PROGRAM: u32 = 0;
const INPUT: u32 = 1;
const OUTPUT: u32 = 2;
const RESULT: u32 = 3;

fn find(host: &mut UsbfsHost, id: (u16, u16)) -> Result<Option<UsbDeviceInfo>, String> {
    let mut infos = [UsbDeviceInfo {
        id: UsbDeviceId { bus: 0, address: 0 },
        vendor: 0,
        product: 0,
        class: 0,
        speed: UsbSpeed::Unknown,
    }; 64];
    let n = host
        .enumerate(&mut infos)
        .map_err(|e| format!("enumerate: {e:?}"))?;
    Ok(infos[..n.min(64)]
        .iter()
        .find(|i| (i.vendor, i.product) == id)
        .copied())
}

fn open(host: &mut UsbfsHost, info: &UsbDeviceInfo) -> Result<UsbDeviceHandle, String> {
    let device = host
        .open(info.id)
        .map_err(|e| format!("open {:?}: {e:?}", info.id))?;
    Ok(Held::from(Box::new(device)
        as Box<
            dyn lemnos_hal::UsbDevice<Error = lemnos_hal::ErrorKind> + Send,
        >))
}

fn now_ns(start: Instant) -> u64 {
    start.elapsed().as_nanos() as u64
}

/// Ticks `tick` until `done` holds or `limit` passes, sleeping to each asked time.
fn drive<T>(
    start: Instant,
    limit: Duration,
    driver: &mut T,
    mut tick: impl FnMut(&mut T, u64) -> Option<u64>,
    mut done: impl FnMut(&mut T) -> bool,
) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        let next = tick(driver, now_ns(start));
        if done(driver) {
            return true;
        }
        let wait = next.map_or(1_000_000, |at| at.saturating_sub(now_ns(start)));
        std::thread::sleep(Duration::from_nanos(wait.clamp(100_000, 50_000_000)));
    }
    false
}

/// Loads the firmware if the boot ROM is on the bus. Returns the runtime device.
pub fn load_firmware(
    host: &mut UsbfsHost,
    firmware: &str,
    start: Instant,
) -> Result<UsbDeviceInfo, String> {
    if let Some(boot) = find(host, BOOT)? {
        println!(
            "boot ROM {:04x}:{:04x} at {:?}, {:?}",
            BOOT.0, BOOT.1, boot.id, boot.speed
        );
        let usb = open(host, &boot)?;
        let entries = [("firmware", ConfigValue::Str(firmware))];
        let mut loader = CoralLoader::start(CoralLoaderNeeds { usb }, &Config::new(&entries))
            .map_err(|s| format!("coral-loader bind: {s:?}"))?;
        let t0 = Instant::now();
        let ended = drive(
            start,
            Duration::from_secs(60),
            &mut loader,
            |l, now| l.tick(now),
            |l| !matches!(l.health(), lemnos_core::Health::Degraded(_)),
        );
        println!(
            "coral-loader: {:?} after {} ms (ended in time: {ended})",
            loader.health(),
            t0.elapsed().as_millis()
        );
    } else {
        println!("no boot ROM on the bus: the firmware is loaded already");
    }
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(10) {
        if let Some(info) = find(host, RUNTIME)? {
            println!(
                "runtime device {:04x}:{:04x} at {:?}, {:?}, {} ms after the load",
                RUNTIME.0,
                RUNTIME.1,
                info.id,
                info.speed,
                t0.elapsed().as_millis()
            );
            return Ok(info);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("the runtime device did not come within 10 s".into())
}

fn post(stream: &MockStream, identity: u64, program: u32) {
    let mut bytes = [0u8; JOB_BYTES];
    let mut writer = Writer::new(&mut bytes);
    RunJob {
        identity,
        program,
        result: RESULT,
    }
    .encode(&mut writer)
    .expect("a job fits");
    let used = writer.len();
    stream.post_job(&bytes[..used]);
}

/// The outputs of each run, and how long each took from post to completion.
pub struct Runs {
    pub outputs: Vec<Vec<u8>>,
    pub times_us: Vec<u128>,
}

/// Binds `coral-edgetpu` to the runtime device, loads `framed`, and runs it `runs` times on
/// `input`.
pub fn infer(
    host: &mut UsbfsHost,
    info: &UsbDeviceInfo,
    framed: &Framed,
    input: &[u8],
    runs: u32,
    start: Instant,
) -> Result<Runs, String> {
    let largest = framed.program.len().max(input.len()).max(
        framed
            .slots
            .iter()
            .map(|o| o.bytes as usize)
            .max()
            .unwrap_or(0),
    );
    let stream = MockStream::with_bytes(BUFFERS, largest.next_multiple_of(4096));
    let usb = open(host, info)?;
    let jobs = Held::from(Box::new(stream.clone())
        as Box<dyn lemnos_hal::StreamEndpoint<Error = lemnos_hal::ErrorKind> + Send>);
    let mut npu = CoralEdgeTpu::start(CoralEdgeTpuNeeds { usb, jobs }, &Config::new(&[]))
        .map_err(|s| format!("coral-edgetpu bind: {s:?}"))?;
    let t0 = Instant::now();
    let up = drive(
        start,
        Duration::from_secs(10),
        &mut npu,
        |n, now| n.tick(now),
        |n| n.is_open(),
    );
    println!(
        "coral-edgetpu: {:?} after {} ms",
        npu.health(),
        t0.elapsed().as_millis()
    );
    if !up {
        return Err("the chip did not come up".into());
    }

    // The stream's buffers come free to the driver on its first take.
    npu.tick(now_ns(start));
    stream.fill(PROGRAM, &framed.program);
    let program = npu
        .load(PROGRAM, framed.program.len() as u32)
        .map_err(|s| format!("load: {s:?}"))?;
    if framed.slots.len() != 2 {
        return Err(format!(
            "{} slots: this check runs one input and one output",
            framed.slots.len()
        ));
    }
    let (in_slot, input_slot) = framed.inputs().next().ok_or("no input")?;
    let (out_slot, output_slot) = framed.outputs().next().ok_or("no output")?;
    stream.fill(INPUT, input);
    let in_bytes = input_slot.bytes;
    npu.attach(program, in_slot, INPUT, in_bytes)
        .map_err(|s| format!("attach input: {s:?}"))?;
    let out_bytes = output_slot.bytes;
    npu.attach(program, out_slot, OUTPUT, out_bytes)
        .map_err(|s| format!("attach output: {s:?}"))?;
    println!("loaded program {program}: {} bytes", framed.program.len());

    let mut outputs = Vec::new();
    let mut times_us = Vec::new();
    for n in 0..runs {
        let t = Instant::now();
        post(&stream, u64::from(n) + 1, program);
        let mut frame = None;
        let done = drive(
            start,
            Duration::from_secs(10),
            &mut npu,
            |n, now| n.tick(now),
            |_| {
                frame = stream.take_frame();
                frame.is_some()
            },
        );
        let elapsed = t.elapsed().as_micros();
        let Some(frame) = frame.filter(|_| done) else {
            return Err(format!(
                "run {n}: no completion in 10 s; {:?}",
                npu.health()
            ));
        };
        // The record is read by the frame's length, as a client reads it: a completion whose
        // frame does not cover the record fails the check.
        if (frame.bytes as usize) < RESULT_BYTES {
            return Err(format!(
                "run {n}: the completion's frame holds {} bytes, the record {RESULT_BYTES}",
                frame.bytes
            ));
        }
        let record = stream.contents(frame.buffer);
        let status = RunResult::decode(&mut Reader::new(&record[..frame.bytes as usize]))
            .map_err(|_| "an undecodable completion")?
            .status;
        stream
            .return_buffer(frame.buffer)
            .map_err(|e| format!("return: {e:?}"))?;
        if status != RunStatus::Done {
            return Err(format!(
                "run {n}: {status:?}, {:?}, {:?}",
                npu.session().last_failure(),
                npu.health()
            ));
        }
        outputs.push(stream.contents(OUTPUT)[..out_bytes as usize].to_vec());
        times_us.push(elapsed);
    }
    println!("counters: {:?}", npu.counters());
    Ok(Runs { outputs, times_us })
}
