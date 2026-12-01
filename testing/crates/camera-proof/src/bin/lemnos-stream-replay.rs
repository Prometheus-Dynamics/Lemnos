//! `lemnos-stream-replay`: the camera service's path through `lemnosd`, one piece at a time, for the
//! staged board run (`testing/board-runs/STREAM-HANG.md`).
//!
//! ```text
//! lemnos-stream-replay [--socket PATH] [--sensor ID] [--isp ID] [--mode N] [--frame-length N]
//!                      [--seconds S] [--be-config FILE] [--second WxH|none] [--read 0|1]
//!                      [--controls 0|1] [--in-flight 1|2]
//! ```
//!
//! The receiver streams the sensor's mode (`--mode`, default 0: 1280x800 RAW10) packed, with no
//! front end: the camera is assembled with the receiver's own `frames` stream only, as the camera
//! service takes it. Each frame is read for `--seconds` (default 60).
//!
//! With `--be-config FILE` (one `pisp_be_tiles_config`, 16720 bytes: the camera service's own bytes,
//! written by the CPU into the job's config buffer just before each post), every frame goes through the back end (`--isp`) as the
//! service sends it: the packed RAW10 rows unpacked by the CPU to 16-bit at stride 2560 into an input
//! buffer, a job posted naming config buffer `n % 2`, that input, output 0 (NV12 at the frame's size)
//! and output 1 (NV12 `--second`, default 640x400; `none` leaves it off), and both outputs waited
//! for. `--in-flight` jobs are on the block at most (default 1); with 2, as the service runs, the
//! next frame is unpacked, its configuration written and its job posted while the last job runs,
//! and the oldest is finished only when two are posted. A refused job is reported with the
//! reason the back end gave.
//!
//! `--read 1` reads every byte of both outputs through this client's mapping, as the application
//! reads them (default 0: the outputs are released unread). `--controls 1` sets, every 15 frames,
//! the exposure (200 or 1000 lines), the analogue gain (code 16 or 32) and the frame length
//! (`--frame-length` or 100 lines more) through a second connection, as the application's controls
//! arrive; a refusal is counted, not fatal.
//!
//! It prints one line a second (frames, jobs, the longest job, refusals) and a summary. Exit status
//! 0 when frames came at least nine tenths of the time and every posted job finished; 1 otherwise;
//! 2 for a bad argument.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_camera_proof::{Options, SocketBus, assemble_with};
use lemnos_client::{Client, FrameStream, HeldFrame, Next, RemoteCaller};
use lemnos_contract_camera_isp::{CameraIsp, IspInput, IspJob, IspOutput, NO_BUFFER};
use lemnos_contract_camera_sensor::{CameraSensor, Controls};
use lemnos_contract_isp_pisp::LAYOUT_BACK_END;
use lemnos_core::{Bound, Encode, Writer};
use lemnos_driver_pisp::uapi::{BeTilesConfig, Wire};
use lemnos_linux_stream::LinuxStreams;

/// The 16-bit input's stride for a 1280-pixel line, as the camera service lays it out.
const INPUT_STRIDE: usize = 2560;

#[derive(Debug)]
struct Args {
    socket: String,
    sensor: Option<String>,
    isp: String,
    mode: u16,
    frame_length: Option<u32>,
    seconds: u64,
    be_config: Option<PathBuf>,
    second: Option<(u32, u32)>,
    read: bool,
    controls: bool,
    in_flight: usize,
}

fn parse() -> Option<Args> {
    let mut args = Args {
        socket: std::env::var("LEMNOSD_SOCKET")
            .unwrap_or_else(|_| "/run/lemnos/lemnosd.sock".to_string()),
        sensor: None,
        isp: "cam0-isp".to_string(),
        mode: 0,
        frame_length: None,
        seconds: 60,
        be_config: None,
        second: Some((640, 400)),
        read: false,
        controls: false,
        in_flight: 1,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next()?;
        match flag.as_str() {
            "--socket" => args.socket = value,
            "--sensor" => args.sensor = Some(value),
            "--isp" => args.isp = value,
            "--mode" => args.mode = value.parse().ok()?,
            "--frame-length" => args.frame_length = Some(value.parse().ok()?),
            "--seconds" => args.seconds = value.parse().ok()?,
            "--be-config" => args.be_config = Some(PathBuf::from(value)),
            "--second" if value == "none" => args.second = None,
            "--second" => {
                let (w, h) = value.split_once('x')?;
                args.second = Some((w.parse().ok()?, h.parse().ok()?));
            }
            "--read" => args.read = value == "1",
            "--controls" => args.controls = value == "1",
            "--in-flight" => args.in_flight = value.parse().ok().filter(|n| (1..=2).contains(n))?,
            _ => return None,
        }
    }
    Some(args)
}

fn out(text: std::fmt::Arguments<'_>) {
    let _ = writeln!(std::io::stdout(), "{text}");
}

/// Packed RAW10 rows (four pixels in five bytes, the low bits last), `stride` bytes each, to
/// 16-bit little-endian values at the top of the 16 bits, `INPUT_STRIDE` bytes a line.
fn unpack_into(raw: &[u8], stride: usize, width: usize, height: usize, to: &mut [u8]) {
    for row in 0..height {
        let Some(line) = raw.get(row * stride..row * stride + width / 4 * 5) else {
            return;
        };
        let Some(dst) = to.get_mut(row * INPUT_STRIDE..row * INPUT_STRIDE + width * 2) else {
            return;
        };
        let (groups, _) = line.as_chunks::<5>();
        let (pixels, _) = dst.as_chunks_mut::<8>();
        for ([a, b, c, d, low], px) in groups.iter().zip(pixels) {
            for (i, high) in [a, b, c, d].into_iter().enumerate() {
                let value = (u16::from(*high) << 2 | u16::from(low >> (2 * i) & 3)) << 6;
                if let Some(pair) = px.get_mut(i * 2..i * 2 + 2) {
                    pair.copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    }
}

fn job(identity: u64, config: u32, input: u32, out0: u32, out1: Option<u32>) -> ([u8; 128], usize) {
    let job = IspJob {
        identity,
        layout: LAYOUT_BACK_END,
        config_buffer: config,
        input_buffer: input,
        outputs: [out0, out1.unwrap_or(NO_BUFFER), NO_BUFFER, NO_BUFFER],
        input_lent: false,
        lent_buffer: 0,
        lent_source: 0,
    };
    let mut buf = [0u8; 128];
    let mut w = Writer::new(&mut buf);
    let n = job.encode(&mut w).map(|()| w.len()).unwrap_or(0);
    (buf, n)
}

/// Job `n`'s frame on output `o`: a refusal is named by its reason (the driver's job end), and a
/// stall or end of the stream is said as such. Two seconds at most with nothing.
fn output(stream: &mut FrameStream, n: u64, o: usize) -> Result<HeldFrame, String> {
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("job {n}: no output {o} in 2 s"));
        }
        match stream
            .next_or_end(left)
            .map_err(|e| format!("output{o}: {e:?}"))?
        {
            Next::Frame(frame) => return Ok(frame),
            Next::JobEnded { identity, reason } => {
                return Err(format!(
                    "job {identity}: refused by the back end: {} ({reason:?})",
                    reason.word()
                ));
            }
            Next::TimedOut => return Err(format!("job {n}: no output {o} in 2 s")),
            Next::Ended(end) => return Err(format!("output{o}: the stream ended: {end:?}")),
            Next::Stalled(state) => out(format_args!("output{o}: producer stalled: {state:?}")),
            Next::Resumed { state } => out(format_args!("output{o}: producer resumed: {state:?}")),
            Next::AtLimit => return Err(format!("output{o}: this reader holds all it may")),
        }
    }
}

/// The back end as the camera service drives it.
struct BackEnd {
    isp: Bound<dyn CameraIsp, RemoteCaller>,
    config: FrameStream,
    input: FrameStream,
    out0: FrameStream,
    out1: Option<FrameStream>,
    image: Vec<u8>,
    /// The service's configuration, written into the job's config buffer before every post.
    settings: Vec<u8>,
    identity: u64,
    /// Jobs posted and not yet finished, oldest first: identity and when it was posted.
    pending: std::collections::VecDeque<(u64, Instant)>,
    in_flight: usize,
}

impl BackEnd {
    fn open(
        client: &Client,
        args: &Args,
        file: &PathBuf,
        width: u32,
        height: u32,
        bayer: lemnos_contract_camera_isp::BayerOrder,
    ) -> Result<Self, String> {
        let bytes = std::fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
        if bytes.len() != BeTilesConfig::SIZE {
            return Err(format!(
                "{}: {} bytes, a configuration is {}",
                file.display(),
                bytes.len(),
                BeTilesConfig::SIZE
            ));
        }
        let list = client.list().map_err(|e| format!("list: {e}"))?;
        let index = list
            .iter()
            .find(|d| d.name == args.isp)
            .map(|d| d.index)
            .ok_or(format!("no device {}", args.isp))?;
        let mut isp = client
            .open::<dyn CameraIsp>(&args.isp)
            .map_err(|e| format!("{}: {e}", args.isp))?;
        let _ = isp.stop();
        isp.set_input(IspInput {
            width,
            height,
            bit_depth: 16,
            bayer,
        })
        .map_err(|s| format!("set_input: {s:?}"))?;
        let nv12 = u32::from_le_bytes(*b"NV12");
        let l0 = isp
            .set_output(
                0,
                IspOutput {
                    width,
                    height,
                    fourcc: nv12,
                    pad_bytes: 0,
                },
            )
            .map_err(|s| format!("set_output 0: {s:?}"))?;
        out(format_args!(
            "output 0: {width}x{height} NV12, stride {} size {}",
            l0.stride, l0.size
        ));
        if let Some((w, h)) = args.second {
            let l1 = isp
                .set_output(
                    1,
                    IspOutput {
                        width: w,
                        height: h,
                        fourcc: nv12,
                        pad_bytes: 0,
                    },
                )
                .map_err(|s| format!("set_output 1: {s:?}"))?;
            out(format_args!(
                "output 1: {w}x{h} NV12, stride {} size {}",
                l1.stride, l1.size
            ));
        }
        let platform = Arc::new(LinuxStreams);
        let mut config = client
            .open_stream_writable(index, "config", platform.clone())
            .map_err(|e| format!("config stream: {e}"))?;
        let input = client
            .open_stream_writable(index, "input", platform.clone())
            .map_err(|e| format!("input stream: {e}"))?;
        let out0 = client
            .open_stream(index, "output0", platform.clone())
            .map_err(|e| format!("output0 stream: {e}"))?;
        let out1 = match args.second {
            Some(_) => Some(
                client
                    .open_stream(index, "output1", platform)
                    .map_err(|e| format!("output1 stream: {e}"))?,
            ),
            None => None,
        };
        isp.start().map_err(|s| format!("isp start: {s:?}"))?;
        let configs = config.layout().buffers;
        if configs < 2 {
            return Err(format!(
                "the config stream has {configs} buffers; the service needs 2"
            ));
        }
        let fewest = [
            input.layout().buffers,
            out0.layout().buffers,
            out1.as_ref().map_or(u32::MAX, |s| s.layout().buffers),
        ]
        .into_iter()
        .min()
        .unwrap_or(0);
        if (fewest as usize) < args.in_flight {
            return Err(format!(
                "{} jobs in flight need as many input and output buffers; a stream has {fewest}",
                args.in_flight
            ));
        }
        for buffer in 0..2 {
            config
                .write(buffer, 0, &bytes)
                .map_err(|e| format!("config write: {e:?}"))?;
        }
        out(format_args!(
            "back end {}: configuration {} bytes in config buffers 0 and 1; buffers: config {configs}, input {}, output0 {}, output1 {}",
            args.isp,
            bytes.len(),
            input.layout().buffers,
            out0.layout().buffers,
            out1.as_ref().map_or(0, |s| s.layout().buffers)
        ));
        Ok(Self {
            isp,
            config,
            input,
            out0,
            out1,
            image: vec![0u8; INPUT_STRIDE * height as usize],
            settings: bytes,
            identity: 1,
            pending: std::collections::VecDeque::with_capacity(2),
            in_flight: args.in_flight,
        })
    }

    /// One frame through the back end: when `in_flight` jobs are already posted, the oldest is
    /// finished first (both outputs waited for, and read when `read`); then this frame is
    /// unpacked into an input buffer, the configuration written into a config buffer, and the job
    /// posted. With 2 in flight, as the camera service runs, the CPU writes the next job's buffers
    /// while the engine runs the last. The finished job's time, if one finished, or why it failed.
    fn run(
        &mut self,
        raw: &[u8],
        stride: usize,
        width: usize,
        height: usize,
        read: bool,
        sum: &mut u64,
    ) -> Result<Option<Duration>, String> {
        let took = if self.pending.len() >= self.in_flight {
            Some(self.finish(read, sum)?)
        } else {
            None
        };
        let n = self.identity;
        unpack_into(raw, stride, width, height, &mut self.image);
        let input = (n % u64::from(self.input.layout().buffers)) as u32;
        self.input
            .write(input, 0, &self.image)
            .map_err(|e| format!("input write: {e:?}"))?;
        let o0 = (n % u64::from(self.out0.layout().buffers)) as u32;
        let o1 = self
            .out1
            .as_ref()
            .map(|s| (n % u64::from(s.layout().buffers)) as u32);
        // As the service does: the configuration written into the job's config buffer by the
        // CPU just before the post.
        let cfg = (n % 2) as u32;
        self.config
            .write(cfg, 0, &self.settings)
            .map_err(|e| format!("config write: {e:?}"))?;
        let (buf, len) = job(n, cfg, input, o0, o1);
        match self.config.post_job(buf.get(..len).unwrap_or(&[])) {
            Ok(true) => {}
            Ok(false) => return Err("the job queue is full".into()),
            Err(e) => return Err(format!("post: {e:?}")),
        }
        self.pending.push_back((n, Instant::now()));
        self.identity += 1;
        Ok(took)
    }

    /// Finishes one posted job: output 0's next frame names it (the engine may end them in any
    /// order), then output 1's. Its time from the post.
    fn finish(&mut self, read: bool, sum: &mut u64) -> Result<Duration, String> {
        let oldest = self.pending.front().map_or(0, |p| p.0);
        let frame0 = match output(&mut self.out0, oldest, 0) {
            Ok(frame) => frame,
            Err(e) => return Err(format!("{e}; counters {:?}", self.isp.counters())),
        };
        let identity = frame0.identity();
        let Some(at) = self.pending.iter().position(|p| p.0 == identity) else {
            return Err(format!(
                "output 0: a frame for job {identity}, which is not pending ({:?})",
                self.pending
            ));
        };
        let posted = self.pending.remove(at).map_or_else(Instant::now, |p| p.1);
        if read {
            *sum = self
                .out0
                .bytes(&frame0)
                .iter()
                .fold(*sum, |s, b| s.wrapping_add(u64::from(*b)));
        }
        self.out0
            .release(frame0)
            .map_err(|e| format!("release: {e:?}"))?;
        if let Some(out1) = self.out1.as_mut() {
            let frame1 = output(out1, identity, 1)?;
            if frame1.identity() != identity {
                return Err(format!(
                    "output 1: job {} where output 0 had job {identity}",
                    frame1.identity()
                ));
            }
            if read {
                *sum = out1
                    .bytes(&frame1)
                    .iter()
                    .fold(*sum, |s, b| s.wrapping_add(u64::from(*b)));
            }
            out1.release(frame1)
                .map_err(|e| format!("release: {e:?}"))?;
        }
        Ok(posted.elapsed())
    }

    /// Finishes what is still posted.
    fn drain(&mut self, read: bool, sum: &mut u64) -> Result<u64, String> {
        let mut done = 0;
        while !self.pending.is_empty() {
            self.finish(read, sum)?;
            done += 1;
        }
        Ok(done)
    }
}

#[allow(clippy::too_many_lines)]
fn run(args: &Args) -> Result<bool, String> {
    let client = Client::connect(&args.socket, "lemnos-stream-replay")
        .map_err(|e| format!("{}: {e}", args.socket))?;
    client.set_timeout(Duration::from_secs(5));
    let bus = SocketBus::new(client);
    let mut camera = assemble_with(
        &bus,
        &Options {
            sensor: args.sensor.clone(),
            mode: args.mode,
        },
        false,
    )
    .map_err(|e| format!("assemble: {e:?}"))?;
    let mode = *camera.mode();
    out(format_args!(
        "camera: sensor {} -> receiver {}, stream {:?} (no front end); mode {}: {}x{} {}-bit",
        camera.sensor().id,
        camera.receiver().id,
        camera.stream(),
        args.mode,
        mode.link.width,
        mode.link.height,
        mode.link.bit_depth
    ));
    let receiver = camera.receiver().clone();
    let stream_name = camera.stream().to_string();
    let mut frames = bus
        .take_stream(&receiver, &stream_name, false)
        .map_err(|e| format!("frames stream: {e:?}"))?;
    let _ = camera.stop();
    camera
        .set_test_pattern(0)
        .map_err(|e| format!("test pattern: {e:?}"))?;
    if let Some(lines) = args.frame_length {
        camera
            .set_controls(Controls {
                frame_length: Some(lines),
                ..Controls::default()
            })
            .map_err(|e| format!("frame length: {e:?}"))?;
    }
    let layout = camera.start().map_err(|e| format!("start: {e:?}"))?;
    out(format_args!(
        "receiver layout: {}x{} {}-bit stride {}",
        layout.width, layout.height, layout.bit_depth, layout.stride
    ));
    let mut back_end = match &args.be_config {
        Some(file) if layout.bit_depth == 10 => Some(BackEnd::open(
            bus.client(),
            args,
            file,
            layout.width,
            layout.height,
            mode.bayer,
        )?),
        Some(_) => {
            let _ = camera.stop();
            return Err(format!(
                "the back end replay takes RAW10 frames; mode {} is {}-bit",
                args.mode, layout.bit_depth
            ));
        }
        None => None,
    };
    let mut controls = if args.controls {
        let name = camera.sensor().id.clone();
        Some(
            bus.client()
                .open::<dyn CameraSensor>(&name)
                .map_err(|e| format!("{name}: {e}"))?,
        )
    } else {
        None
    };

    let started = Instant::now();
    let end = started + Duration::from_secs(args.seconds);
    let mut next_report = started + Duration::from_secs(1);
    let (mut taken, mut jobs, mut silent, mut refused) = (0u64, 0u64, 0u64, 0u64);
    let mut longest = Duration::ZERO;
    let mut sum = 0u64;
    let mut failure = None;
    while Instant::now() < end {
        let Some(frame) = frames
            .next_frame(Duration::from_secs(1))
            .map_err(|e| format!("frames: {e:?}"))?
        else {
            silent += 1;
            out(format_args!("no frame for 1 s (after {taken})"));
            continue;
        };
        taken += 1;
        if let Some(be) = back_end.as_mut() {
            let raw = frames.bytes(&frame);
            match be.run(
                raw,
                layout.stride as usize,
                layout.width as usize,
                layout.height as usize,
                args.read,
                &mut sum,
            ) {
                Ok(Some(took)) => {
                    jobs += 1;
                    longest = longest.max(took);
                }
                Ok(None) => {}
                Err(why) => {
                    failure = Some(why);
                    let _ = frames.release(frame);
                    break;
                }
            }
        } else if args.read {
            sum = frames
                .bytes(&frame)
                .iter()
                .fold(sum, |s, b| s.wrapping_add(u64::from(*b)));
        }
        frames
            .release(frame)
            .map_err(|e| format!("release: {e:?}"))?;
        if let Some(sensor) = controls.as_mut()
            && taken.is_multiple_of(15)
        {
            let high = (taken / 15).is_multiple_of(2);
            let lines = args.frame_length.unwrap_or(2091) + if high { 100 } else { 0 };
            refused += u64::from(sensor.set_exposure(if high { 1000 } else { 200 }).is_err());
            refused += u64::from(
                sensor
                    .set_analogue_gain(if high { 32 } else { 16 })
                    .is_err(),
            );
            refused += u64::from(sensor.set_frame_length(lines).is_err());
        }
        if Instant::now() >= next_report {
            next_report += Duration::from_secs(1);
            out(format_args!(
                "t={} s frames {taken} jobs {jobs} longest job {} us silent {silent} refused {refused}",
                started.elapsed().as_secs(),
                longest.as_micros()
            ));
        }
    }
    let _ = camera.stop();
    if let Some(be) = back_end.as_mut() {
        if failure.is_none() {
            match be.drain(args.read, &mut sum) {
                Ok(done) => jobs += done,
                Err(why) => failure = Some(why),
            }
        }
        out(format_args!("back end counters: {:?}", be.isp.counters()));
        let _ = be.isp.stop();
    }
    let secs = started.elapsed().as_secs_f64();
    out(format_args!(
        "summary: {taken} frames in {secs:.1} s ({:.1} fps), {jobs} back-end jobs, longest {} us, silent seconds {silent}, control refusals {refused}, read sum {sum:016x}",
        taken as f64 / secs.max(0.001),
        longest.as_micros()
    ));
    if let Some(why) = &failure {
        out(format_args!("FAILED: {why}"));
    }
    let enough = silent * 10 <= args.seconds;
    Ok(failure.is_none() && taken > 0 && enough && (back_end.is_none() || jobs == taken))
}

fn main() -> ExitCode {
    let Some(args) = parse() else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: lemnos-stream-replay [--socket PATH] [--sensor ID] [--isp ID] [--mode N] [--frame-length N] [--seconds S] [--be-config FILE] [--second WxH|none] [--read 0|1] [--controls 0|1]"
        );
        return ExitCode::from(2);
    };
    match run(&args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(why) => {
            out(format_args!("FAILED: {why}"));
            ExitCode::from(1)
        }
    }
}
