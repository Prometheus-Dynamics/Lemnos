//! Simulated `image.scaler/1` block (`SimScaler`) for off-board testing.
//!
//! Serves jobs on the `scale` job stream using exact integer area and bilinear resampling across
//! seven packed and planar formats (`GREY`, `RG24`, `BG24`, `BGRA`, `NV12`, `NV21`, `YU12`).
//! `R8  ` is intentionally omitted so consumers can test unsupported-format refusal.

use lemnos_contract_image_scaler::{
    Counters, Filter, ImageScaler, JOB_BYTES, MAX_STREAM_NAME, ScaleJob, ScalerInfo,
};
use lemnos_core::{
    Config, ConfigError, Decode, ErrorKind, Health, Key, Kind, Lifecycle, Reader, Result, Status,
    StreamHandle, driver,
};
use lemnos_hal::blocks::StreamFrame;

const GREY: u32 = u32::from_le_bytes(*b"GREY");
const RG24: u32 = u32::from_le_bytes(*b"RG24");
const BG24: u32 = u32::from_le_bytes(*b"BG24");
const BGRA: u32 = u32::from_le_bytes(*b"BGRA");
const NV12: u32 = u32::from_le_bytes(*b"NV12");
const NV21: u32 = u32::from_le_bytes(*b"NV21");
const YU12: u32 = u32::from_le_bytes(*b"YU12");

/// Pixel formats supported by [`SimScaler`], as little-endian four-character codes.
pub const SCALER_FORMATS: [u32; 7] = [GREY, RG24, BG24, BGRA, NV12, NV21, YU12];

/// Default maximum width and height for [`SimScaler`], in pixels.
pub const SCALER_MAX_SIDE: u32 = 64;

/// How often the job stream is polled when idle (1 ms).
const POLL_NS: u64 = 1_000_000;

/// Maximum jobs handled in a single tick.
const JOBS_PER_TICK: u32 = 8;

/// Maximum stream buffers tracked in the held bitmask.
const MAX_BUFFERS: u32 = 64;

/// Scratch size for draining a raw job entry off the ring.
const LONGEST_JOB: usize = 4096;

/// Settings accepted by `sim-scaler`.
const KEYS: &[Key] = &[Key::optional("max_side", Kind::Int)];

/// Geometry of one image plane inside a flat buffer.
#[derive(Clone, Copy)]
struct Plane {
    offset: usize,
    width: usize,
    height: usize,
    ch: usize,
    row_bytes: usize,
    bytes: usize,
}

/// Validated multi-plane layout of a frame.
struct FrameLayout {
    planes: [Plane; 3],
    plane_count: usize,
    total_bytes: usize,
}

impl FrameLayout {
    fn planes(&self) -> &[Plane] {
        &self.planes[..self.plane_count]
    }
}

/// Computes plane geometry for `(fourcc, width, height)` when valid and within `max_side`.
fn layout_for(fourcc: u32, width: u32, height: u32, max_side: u32) -> Option<FrameLayout> {
    if width == 0 || height == 0 || width > max_side || height > max_side {
        return None;
    }
    let w = usize::try_from(width).ok()?;
    let h = usize::try_from(height).ok()?;
    let empty = Plane {
        offset: 0,
        width: 0,
        height: 0,
        ch: 0,
        row_bytes: 0,
        bytes: 0,
    };

    let single = |ch: usize| -> Option<FrameLayout> {
        let row_bytes = w.checked_mul(ch)?;
        let bytes = row_bytes.checked_mul(h)?;
        let p0 = Plane {
            offset: 0,
            width: w,
            height: h,
            ch,
            row_bytes,
            bytes,
        };
        Some(FrameLayout {
            planes: [p0, empty, empty],
            plane_count: 1,
            total_bytes: bytes,
        })
    };

    match fourcc {
        GREY => single(1),
        RG24 | BG24 => single(3),
        BGRA => single(4),
        NV12 | NV21 => {
            if w % 2 != 0 || h % 2 != 0 {
                return None;
            }
            let y_bytes = w.checked_mul(h)?;
            let uv_h = h / 2;
            let uv_bytes = w.checked_mul(uv_h)?;
            let total = y_bytes.checked_add(uv_bytes)?;
            let p0 = Plane {
                offset: 0,
                width: w,
                height: h,
                ch: 1,
                row_bytes: w,
                bytes: y_bytes,
            };
            let p1 = Plane {
                offset: y_bytes,
                width: w / 2,
                height: uv_h,
                ch: 2,
                row_bytes: w,
                bytes: uv_bytes,
            };
            Some(FrameLayout {
                planes: [p0, p1, empty],
                plane_count: 2,
                total_bytes: total,
            })
        }
        YU12 => {
            if w % 2 != 0 || h % 2 != 0 {
                return None;
            }
            let y_bytes = w.checked_mul(h)?;
            let cw = w / 2;
            let ch_rows = h / 2;
            let c_bytes = cw.checked_mul(ch_rows)?;
            let v_off = y_bytes.checked_add(c_bytes)?;
            let total = v_off.checked_add(c_bytes)?;
            let p0 = Plane {
                offset: 0,
                width: w,
                height: h,
                ch: 1,
                row_bytes: w,
                bytes: y_bytes,
            };
            let p1 = Plane {
                offset: y_bytes,
                width: cw,
                height: ch_rows,
                ch: 1,
                row_bytes: cw,
                bytes: c_bytes,
            };
            let p2 = Plane {
                offset: v_off,
                width: cw,
                height: ch_rows,
                ch: 1,
                row_bytes: cw,
                bytes: c_bytes,
            };
            Some(FrameLayout {
                planes: [p0, p1, p2],
                plane_count: 3,
                total_bytes: total,
            })
        }
        _ => None,
    }
}

/// Source coordinate span `[start, end)` covered by output index `i` under box-area filtering.
fn area_block(i: usize, s: usize, d: usize) -> (usize, usize) {
    let start = i * s / d;
    let end = ((i + 1) * s / d).max(start + 1);
    (start, end)
}

/// Source sample pair `(i0, i1)` and 8-bit fractional weight `f` for bilinear filtering.
fn bilinear_tap(i: usize, s: usize, d: usize) -> (usize, usize, u32) {
    let p = ((2 * i + 1) * s * 256) as isize / (2 * d) as isize - 128;
    if p <= 0 {
        (0, 0, 0)
    } else {
        let p = p as usize;
        let i0 = (p >> 8).min(s - 1);
        let i1 = (i0 + 1).min(s - 1);
        (i0, i1, (p & 255) as u32)
    }
}

/// Resamples a single plane from `src` into `dst` with exact integer math.
fn resample_plane(src: &[u8], sp: Plane, dst: &mut [u8], dp: Plane, filter: Filter) {
    debug_assert_eq!(sp.ch, dp.ch);
    let ch = sp.ch;
    match filter {
        Filter::Area => {
            for dy in 0..dp.height {
                let (y0, y1) = area_block(dy, sp.height, dp.height);
                for dx in 0..dp.width {
                    let (x0, x1) = area_block(dx, sp.width, dp.width);
                    let n = ((y1 - y0) * (x1 - x0)) as u64;
                    let dst_off = dy * dp.row_bytes + dx * ch;
                    for c in 0..ch {
                        let mut sum = 0u64;
                        for sy in y0..y1 {
                            let row = sy * sp.row_bytes;
                            for sx in x0..x1 {
                                sum += u64::from(src[row + sx * ch + c]);
                            }
                        }
                        dst[dst_off + c] = ((sum + n / 2) / n) as u8;
                    }
                }
            }
        }
        Filter::Bilinear => {
            for dy in 0..dp.height {
                let (y0, y1, fy) = bilinear_tap(dy, sp.height, dp.height);
                let row0 = y0 * sp.row_bytes;
                let row1 = y1 * sp.row_bytes;
                for dx in 0..dp.width {
                    let (x0, x1, fx) = bilinear_tap(dx, sp.width, dp.width);
                    let dst_off = dy * dp.row_bytes + dx * ch;
                    for c in 0..ch {
                        let a = u32::from(src[row0 + x0 * ch + c]);
                        let b = u32::from(src[row0 + x1 * ch + c]);
                        let c0 = u32::from(src[row1 + x0 * ch + c]);
                        let d0 = u32::from(src[row1 + x1 * ch + c]);
                        let top = a * (256 - fx) + b * fx;
                        let bottom = c0 * (256 - fx) + d0 * fx;
                        let v = (top * (256 - fy) + bottom * fy + 32768) >> 16;
                        dst[dst_off + c] = v as u8;
                    }
                }
            }
        }
    }
}

/// Simulated `image.scaler/1` driver.
#[driver("sim-scaler", provides = [ImageScaler])]
pub struct SimScaler {
    /// Job stream carrying `ScaleJob` requests and completion frames.
    #[needs(job)]
    scale: StreamHandle,
    max_side: u32,
    held: u64,
    attached: bool,
    sequence: u64,
    counters: Counters,
    src_buf: Vec<u8>,
    dst_buf: Vec<u8>,
}

impl SimScaler {
    fn holds(&self, buffer: u32) -> bool {
        buffer < MAX_BUFFERS && self.held & (1 << buffer) != 0
    }

    fn set_held(&mut self, buffer: u32, held: bool) {
        if buffer < MAX_BUFFERS {
            if held {
                self.held |= 1 << buffer;
            } else {
                self.held &= !(1 << buffer);
            }
        }
    }

    fn take_free(&mut self) -> core::result::Result<(), ErrorKind> {
        for _ in 0..self.scale.buffer_count() {
            let Some(buffer) = self.scale.next_buffer()? else {
                break;
            };
            self.set_held(buffer, true);
        }
        Ok(())
    }

    fn give_up_all(&mut self) -> core::result::Result<(), ErrorKind> {
        while self.held != 0 {
            let buffer = self.held.trailing_zeros();
            self.scale.publish(StreamFrame {
                buffer,
                bytes: 0,
                sequence: 0,
                identity: 0,
                timestamp_ns: 0,
                end_ns: 0,
            })?;
            self.set_held(buffer, false);
        }
        self.attached = false;
        Ok(())
    }

    /// Synchronizes held buffers with the currently attached consumer.
    fn refresh(&mut self) -> core::result::Result<bool, ErrorKind> {
        if self.held != 0 && !self.scale.buffer_current(self.held.trailing_zeros())? {
            self.give_up_all()?;
        }
        if !self.attached {
            let Some(buffer) = self.scale.next_buffer()? else {
                return Ok(false);
            };
            self.set_held(buffer, true);
            if !self.scale.buffer_current(buffer)? {
                self.give_up_all()?;
                return Ok(false);
            }
            self.attached = true;
        }
        self.take_free()?;
        Ok(true)
    }

    /// Runs one decoded `ScaleJob`, returning the number of output bytes written on success.
    fn run_job(&mut self, job: &ScaleJob) -> Option<u32> {
        if job.input.fourcc != job.output.fourcc || job.input.buffer == job.output.buffer {
            return None;
        }
        if !self.holds(job.input.buffer) || !self.holds(job.output.buffer) {
            return None;
        }
        let in_layout = layout_for(
            job.input.fourcc,
            job.input.width,
            job.input.height,
            self.max_side,
        )?;
        let out_layout = layout_for(
            job.output.fourcc,
            job.output.width,
            job.output.height,
            self.max_side,
        )?;
        if job.input.stride as usize != in_layout.planes()[0].row_bytes {
            return None;
        }
        if job.output.stride != 0 && job.output.stride as usize != out_layout.planes()[0].row_bytes
        {
            return None;
        }

        self.src_buf.resize(in_layout.total_bytes, 0);
        if !matches!(
            self.scale.read(job.input.buffer, 0, &mut self.src_buf),
            Ok(true)
        ) {
            return None;
        }

        self.dst_buf.resize(out_layout.total_bytes, 0);
        for (&sp, &dp) in in_layout.planes().iter().zip(out_layout.planes().iter()) {
            let src_slice = &self.src_buf[sp.offset..sp.offset + sp.bytes];
            let dst_slice = &mut self.dst_buf[dp.offset..dp.offset + dp.bytes];
            resample_plane(src_slice, sp, dst_slice, dp, job.filter);
        }

        if !matches!(
            self.scale.write(job.output.buffer, 0, &self.dst_buf),
            Ok(true)
        ) {
            return None;
        }

        u32::try_from(out_layout.total_bytes).ok()
    }

    /// Serves up to [`JOBS_PER_TICK`] jobs from the stream. Returns `true` when the cap was hit.
    fn serve(&mut self, now_ns: u64) -> core::result::Result<bool, ErrorKind> {
        if !self.refresh()? {
            return Ok(false);
        }
        let mut encoded = [0u8; LONGEST_JOB];
        let mut taken = 0;
        while taken < JOBS_PER_TICK {
            let Some(len) = self.scale.next_job(&mut encoded)? else {
                break;
            };
            taken += 1;

            let decoded = encoded.get(..len).and_then(|bytes| {
                if bytes.len() > JOB_BYTES {
                    return None;
                }
                let mut reader = Reader::new(bytes);
                let job = ScaleJob::decode(&mut reader).ok()?;
                (reader.remaining() == 0).then_some(job)
            });
            let Some(job) = decoded else {
                self.counters.errors += 1;
                self.scale.fault_consumer()?;
                self.give_up_all()?;
                return Ok(false);
            };

            if !self.refresh()? {
                return Ok(false);
            }

            let mut made = self.run_job(&job);
            let output = job.output.buffer;
            if self.holds(output) {
                let frame = StreamFrame {
                    buffer: output,
                    bytes: made.unwrap_or(0),
                    sequence: self.sequence,
                    identity: job.identity,
                    timestamp_ns: now_ns,
                    end_ns: 0,
                };
                if made.is_some() && self.scale.publish(frame).is_err() {
                    made = None;
                    self.scale.publish(StreamFrame { bytes: 0, ..frame })?;
                } else if made.is_none() {
                    self.scale.publish(frame)?;
                }
                self.set_held(output, false);
                self.sequence = self.sequence.wrapping_add(1);
            }
            if made.is_some() {
                self.counters.jobs += 1;
            } else {
                self.counters.errors += 1;
            }
        }
        Ok(taken >= JOBS_PER_TICK)
    }
}

impl Lifecycle for SimScaler {
    type Needs = SimScalerNeeds;
    const TICKS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if let Some(side) = cfg.int("max_side")
            && !u32::try_from(side).is_ok_and(|side| (1..=65535).contains(&side))
        {
            return Err(ConfigError::new("max_side", "must be 1 to 65535"));
        }
        Ok(())
    }

    fn start(needs: SimScalerNeeds, cfg: &Config<'_>) -> Result<Self> {
        let max_side = match cfg.int("max_side") {
            None => SCALER_MAX_SIDE,
            Some(v) => u32::try_from(v)
                .ok()
                .filter(|&s| (1..=65535).contains(&s))
                .ok_or(Status::INVALID_ARGUMENT)?,
        };
        Ok(Self {
            scale: needs.scale,
            max_side,
            held: 0,
            attached: false,
            sequence: 0,
            counters: Counters::default(),
            src_buf: Vec::new(),
            dst_buf: Vec::new(),
        })
    }

    fn health(&self) -> Health {
        Health::Ok
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let more = self.serve(now_ns).unwrap_or(false);
        Some(if more {
            now_ns
        } else {
            now_ns.saturating_add(POLL_NS)
        })
    }
}

impl ImageScaler for SimScaler {
    fn info(&mut self) -> Result<ScalerInfo> {
        Ok(ScalerInfo {
            max_width: self.max_side,
            max_height: self.max_side,
        })
    }

    fn format_count(&mut self) -> Result<u16> {
        Ok(SCALER_FORMATS.len() as u16)
    }

    fn format(&mut self, index: u16) -> Result<u32> {
        SCALER_FORMATS
            .get(usize::from(index))
            .copied()
            .ok_or(Status::NOT_FOUND)
    }

    fn job_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = b"scale";
        debug_assert!(name.len() <= MAX_STREAM_NAME);
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.counters)
    }
}
