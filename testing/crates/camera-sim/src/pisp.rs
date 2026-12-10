//! The two PiSP blocks as the modules would present them to the drivers, over files.
//!
//! The drivers are the real ones: `lemnos-driver-pisp` binds `pisp-fe` and `pisp-be` as it does on a
//! board, and only the block under them is replaced ([`install`]). Each stand-in does what the
//! module and the silicon do for a job, by device address: it checks the configuration the way the
//! module does (`fe_job::check`, `be_job` shapes), takes it from the memory the driver gave the
//! module, reads and writes only what was registered, and finishes the job. What it makes is the
//! shared scene ([`crate::scene`]): the front end writes it as 16-bit Bayer at the frame rate the
//! sensor model's registers give, the back end reads its input and writes NV12 whose luma is the
//! input's high byte. A front end fed by a synthetic camera ([`crate::synth`]) writes that camera's
//! frame instead, rendered from the codes in force on it, at the camera's period.
//!
//! Each block belongs to the chain of the board its driver was bound on ([`Home::lookup`] by the
//! board's name, which the driver's settings carry): the process's own chain, or an instance's. The
//! hook is installed once per process ([`install`]) and serves both, so an instance has blocks of
//! its own and shares none with another.

use std::collections::VecDeque;
use std::os::fd::{AsFd, BorrowedFd};
use std::sync::{Arc, Mutex, PoisonError};

/// The simulated front end's readout, from a frame's start to its end of frame: the figure the
/// c1 board run measured (about 7.3 ms, BR1 12.13). A stand-in for the sensor's timing.
const SIM_READOUT_NS: u64 = 7_300_000;

use lemnos_contract_camera_isp::Counters;
use lemnos_core::{Result, Status};
use lemnos_driver_pisp::be_hw as be;
use lemnos_driver_pisp::be_job::{KernelJob, addr_output};
use lemnos_driver_pisp::fe_hw as fe;
use lemnos_driver_pisp::fe_job::{self, CONFIG_BYTES as FE_CONFIG_BYTES, Fixed, STATS_BYTES};
use lemnos_driver_pisp::uapi::{
    AGC_STATS_NUM_BINS, AGC_STATS_NUM_ROW_SUMS, AWB_STATS_SIZE, BeTilesConfig, CDAF_STATS_SIZE,
    FeConfig, RawStatistics, Wire, fe_enable,
};
use lemnos_driver_pisp_sys::CONFIG_BYTES as BE_CONFIG_BYTES;
use lemnos_linux_sys::mmap::Mapping;

use crate::chain::{Chain, Home, LEGACY, Pace};
use crate::scene;
use crate::synth::SynthState;

/// Gives every `pisp-fe` and `pisp-be` this process binds a simulated block of its board's chain.
/// `false` if another hook was installed before this crate's: nothing is changed then. Installing
/// again is `true` and changes nothing.
#[must_use]
pub fn install() -> bool {
    static OURS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OURS.get_or_init(|| {
        be::install_simulated(|settings| Box::new(BeBlock::on(Home::lookup(settings.board()))))
            && fe::install_simulated(|settings| {
                let home = Home::lookup(settings.board());
                let block = FeBlock::on(home.clone(), settings.device());
                lock(&home.chain().front_ends).push(block.clone());
                Box::new(block)
            })
    })
}

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Set by a test: the front end is stepped by the sensor and not started by its jobs.
static PACED: AtomicBool = AtomicBool::new(false);
/// A test knob: every frame is stamped this many nanoseconds before its start. Zero is the
/// simulator as the hardware runs. A stale stamp makes the chain proof fail on its age check.
pub static STALE_NS: AtomicU64 = AtomicU64::new(0);

/// Puts every front end and receiver on the sensor's clock (`true`: a sensor step starts their
/// frames, a job does not) or back on demand (`false`: a job starts the next frame, as the chain
/// proof's runs need). A process's blocks share it.
pub fn set_paced(paced: bool) {
    PACED.store(paced, Ordering::SeqCst);
}

/// Whether the front ends and the receiver wait for a sensor step instead of their consumers.
pub fn is_paced() -> bool {
    PACED.load(Ordering::SeqCst)
}

/// The jobs queued in the front ends of the process's own chain, in total: the jobs the driver has passed to
/// the block and no start has taken yet. A consumer's post reaches the block on the driver's next
/// tick, so a test that posts and then steps the sensor waits for this count first.
#[must_use]
pub fn jobs_queued() -> usize {
    let blocks: Vec<FeBlock> = lock(&LEGACY.front_ends).clone();
    blocks
        .iter()
        .map(|block| block.with(|b| b.pending.len()))
        .sum()
}

/// One sensor start, for every front end of the process's own chain: each with a job queued makes
/// its frame; each with none drops the start and counts it, as the hardware counts a start with no
/// buffer.
pub fn step_front_ends(start: u64) {
    let blocks: Vec<FeBlock> = lock(&LEGACY.front_ends).clone();
    for block in blocks {
        block.with(|b| b.step_at(start));
    }
}

/// Memory the block can reach, by device address: a dma-buf (or a memfd where the host has no
/// heap) mapped whole, since a dma-buf can be mapped but not read or written with `pread`.
struct Region {
    addr: u64,
    map: Mapping,
    /// Which buffer it is: its device and inode.
    id: (u64, u64),
    size: u64,
}

impl Region {
    /// A region at `addr` over `memory`, which is mapped writable. `NO_MEMORY` if it can't be.
    fn over(memory: BorrowedFd<'_>, addr: u64) -> Result<Self> {
        Self::over_with(memory, addr, true)
    }

    /// A region at `addr` over `memory`, mapped writable or read-only. A write into a read-only
    /// region is refused, as the real block's read-only mapping of a lent buffer refuses it.
    fn over_with(memory: BorrowedFd<'_>, addr: u64, writable: bool) -> Result<Self> {
        let size = lemnos_linux_sys::dma_buf::size(memory).map_err(|_| Status::IO)?;
        let len = usize::try_from(size).map_err(|_| Status::IO)?;
        let map = Mapping::new(memory, len, 0, writable).map_err(|_| Status::NO_MEMORY)?;
        Ok(Self {
            addr,
            map,
            id: identity(memory)?,
            size,
        })
    }
}

fn identity(fd: BorrowedFd<'_>) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let file = std::fs::File::from(fd.try_clone_to_owned().map_err(|_| Status::IO)?);
    let meta = file.metadata().map_err(|_| Status::IO)?;
    Ok((meta.dev(), meta.ino()))
}

/// The region `len` bytes at `addr` are in, and where in it.
fn find<'a>(
    mut regions: impl Iterator<Item = &'a Region>,
    addr: u64,
    len: u64,
) -> Option<(&'a Region, usize)> {
    regions.find_map(|r| {
        let end = addr.checked_add(len)?;
        if addr >= r.addr && end <= r.addr + r.size {
            Some((r, usize::try_from(addr - r.addr).ok()?))
        } else {
            None
        }
    })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------- the front end

const FE_CONFIG: u64 = 0x1000_0000;
const FE_REGIONS: u64 = 0x8000_0000;
const FE_MEMORY: u64 = 0x4000_0000;
const REGION_SPAN: u64 = 0x0100_0000;
/// The module's room for registered memory.
const MAX_REGIONS: usize = 14;

struct FeState {
    configs: Option<Region>,
    regions: Vec<Option<Region>>,
    buffers: Vec<Option<Region>>,
    given: u32,
    output0_bytes: u32,
    fixed: Option<Fixed>,
    started: bool,
    pending: VecDeque<fe::Job>,
    finished: VecDeque<fe::Finished>,
    copy: Option<Box<[u8; FE_CONFIG_BYTES]>>,
    parsed: Box<FeConfig>,
    /// Reusable decoded statistics struct (23 KiB, kept off the stack).
    stats_raw: Box<RawStatistics>,
    /// Reusable wire-encoded statistics buffer (`STATS_BYTES` bytes, kept off the stack).
    stats_bytes: Box<[u8; STATS_BYTES]>,
    /// Output 0's picture, made at `go`.
    picture: Vec<u8>,
    sequence: u64,
    counters: Counters,
    /// The chain the block is on, and the synthetic camera that feeds it, if one does (the chain's
    /// camera whose receiver has the block's device).
    home: Home,
    device: String,
    /// Paced against the clock (an instance's [`Pace::Real`]): the next start due.
    real_next: Option<u64>,
}

impl Default for FeState {
    fn default() -> Self {
        Self {
            configs: None,
            regions: Vec::new(),
            buffers: Vec::new(),
            given: 0,
            output0_bytes: 0,
            fixed: None,
            started: false,
            pending: VecDeque::new(),
            finished: VecDeque::new(),
            copy: None,
            parsed: Box::default(),
            stats_raw: Box::default(),
            stats_bytes: vec![0u8; STATS_BYTES]
                .into_boxed_slice()
                .try_into()
                .expect("STATS_BYTES"),
            picture: Vec::new(),
            sequence: 0,
            counters: Counters::default(),
            home: Home::default(),
            device: String::new(),
            real_next: None,
        }
    }
}

/// The front end's block.
#[derive(Clone, Default)]
pub struct FeBlock(Arc<Mutex<FeState>>);

impl FeState {
    fn reach(&self, addr: u64, len: u64) -> Option<(&Region, usize)> {
        let regions = self
            .configs
            .iter()
            .chain(self.regions.iter().flatten())
            .chain(self.buffers.iter().flatten());
        find(regions, addr, len)
    }

    fn put(&self, addr: u64, data: &[u8]) -> bool {
        self.reach(addr, data.len() as u64)
            .is_some_and(|(region, at)| region.map.write_bytes(at, data).is_some())
    }

    fn chain(&self) -> &Chain {
        self.home.chain()
    }

    /// The synthetic camera feeding this block, if one does.
    fn camera(&self) -> Option<String> {
        self.chain().camera_of(&self.device)
    }

    /// Whether the sensor feeding the block streams, when it started, and its frame period (ns).
    fn feed(&self) -> (bool, u64, u64) {
        let chain = self.chain();
        if let Some(camera) = self.camera() {
            let failed = chain.faults_of(Some(&camera)).sensor.is_some();
            return chain
                .with_synth(&camera, |s| {
                    (s.streaming && !failed, s.started_at, s.period_ns())
                })
                .unwrap_or((false, 0, 1));
        }
        let (streaming, started) = chain.with_world(|w| (w.streaming, w.started_at));
        (streaming, started, chain.period_ns())
    }

    /// Demand mode: a queued job starts the sensor's next frame, which is taken from the sensor's
    /// schedule, so a frame is never stamped late by the host's scheduling. An instance paced against
    /// the clock makes its due frames instead ([`FeState::run_real`]).
    fn run(&mut self) {
        let (streaming, started, period) = self.feed();
        if !self.started || !streaming {
            self.real_next = None;
            return;
        }
        if self.home.is_instance() && self.chain().pace() == Pace::Real {
            self.run_real(started, period);
            return;
        }
        if (!self.home.is_instance() && PACED.load(Ordering::SeqCst)) || self.pending.is_empty() {
            return;
        }
        let chain = self.home.chain();
        let now = chain.clock.now();
        let due = match self.camera() {
            Some(camera) => chain
                .with_synth(&camera, |s| s.take_start(now, period))
                .unwrap_or(now + period),
            None => chain.clock.take_start(period),
        };
        chain.clock.advance_to(due);
        self.start_frame(due);
    }

    /// Paced against the clock: each start due since the last look makes a frame with a job queued,
    /// and is dropped and counted with none. The grid starts a period after the sensor's start.
    fn run_real(&mut self, started: u64, period: u64) {
        let now = self.chain().source_now();
        let mut next = self.real_next.unwrap_or(started + period);
        while next <= now {
            if self.pending.is_empty() {
                self.counters.dropped += 1;
                self.begin_synth();
            } else {
                self.start_frame(next);
            }
            next += period;
        }
        self.real_next = Some(next);
    }

    /// A synthetic camera's frame begins (made or dropped): its codes in force, if a camera feeds
    /// the block.
    fn begin_synth(&mut self) -> Option<(crate::synth::Codes, String)> {
        let camera = self.camera()?;
        let id = self.sequence + self.counters.dropped;
        let codes = self.chain().with_synth(&camera, |s| s.begin_frame(id))?;
        Some((codes, camera))
    }

    /// Output 0's picture for a synthetic camera's frame: its codes rendered, 16-bit little-endian
    /// with the 10 bits moved up 6, `stride` bytes a line.
    fn render_synth(&mut self, codes: crate::synth::Codes, camera: &str) {
        let Some(fixed) = self.fixed else {
            return;
        };
        let stride = fixed.output_stride as usize;
        let (width, height) = (u32::from(fixed.width), u32::from(fixed.height));
        let picture = &mut self.picture;
        self.home.chain().with_synth(camera, |s| {
            let line_time = s.mode().map_or(0, |m| m.line_time_ps);
            for y in 0..height {
                for x in 0..width {
                    let at = y as usize * stride + x as usize * 2;
                    let code = s.sensor.code(&codes, line_time, x, y, width) << 6;
                    if let Some(slot) = picture.get_mut(at..at + 2) {
                        slot.copy_from_slice(&code.to_le_bytes());
                    }
                }
            }
        });
    }

    /// Paced mode: the sensor's start `start`. With a job queued it makes the frame; with none the
    /// start is dropped and counted (no buffer).
    fn step_at(&mut self, start: u64) {
        if !self.started || !self.feed().0 {
            return;
        }
        if self.pending.is_empty() {
            self.counters.dropped += 1;
            return;
        }
        self.start_frame(start);
    }

    /// Makes the frame for the oldest queued job, which the sensor started at `due`.
    ///
    /// A paused camera (`sim.camera/1` `pause`) sends the block nothing: the start is taken and its
    /// frame begins on the sensor, but the job stays queued and no frame is made, and the first
    /// frame left unmade is kept, as the receiver keeps it.
    fn start_frame(&mut self, due: u64) {
        if self.pending.is_empty() {
            return;
        }
        if let Some(camera) = self.camera() {
            let mut faults = self.chain().faults_of(Some(&camera));
            if faults.silent || faults.held {
                faults
                    .first_unmade
                    .get_or_insert(self.sequence + self.counters.dropped);
                drop(faults);
                self.begin_synth();
                self.sequence += 1;
                return;
            }
        }
        let Some(job) = self.pending.pop_front() else {
            return;
        };
        let Some(fixed) = self.fixed else {
            self.counters.errors += 1;
            return;
        };
        let config = job.range[0];
        let copy = self
            .copy
            .get_or_insert_with(|| Box::new([0; FE_CONFIG_BYTES]));
        let read = config.len == FE_CONFIG_BYTES as u64
            && find(
                self.configs.iter().chain(self.regions.iter().flatten()),
                config.addr,
                config.len,
            )
            .is_some_and(|(region, at)| {
                region
                    .map
                    .as_slice()
                    .get(at..at + FE_CONFIG_BYTES)
                    .is_some_and(|bytes| {
                        copy.copy_from_slice(bytes);
                        true
                    })
            });
        // The module's checks, on its copy: no address may come from the configuration.
        let shape = if read && self.parsed.read_from(&copy[..]).is_ok() {
            fe_job::check(&self.parsed, &fixed).ok()
        } else {
            None
        };
        let Some(shape) = shape.filter(|s| s.count() == job.count) else {
            self.counters.errors += 1;
            return;
        };
        if let Some((codes, camera)) = self.begin_synth() {
            self.render_synth(codes, &camera);
        }
        let output0 = self
            .buffers
            .get(job.buffer as usize)
            .and_then(Option::as_ref)
            .map(|m| m.addr);
        let mut ok = output0.is_some_and(|addr| self.put(addr, &self.picture));
        let mut next = 1;
        if shape.stats {
            let r = job.range[next];
            compute_stats(&self.picture, &fixed, &self.parsed, &mut self.stats_raw);
            ok &= r.len == STATS_BYTES as u64
                && self.stats_raw.write_to(&mut self.stats_bytes[..]).is_ok()
                && self.put(r.addr, &self.stats_bytes[..]);
            next += 1;
        }
        if shape.output1 {
            let r = job.range[next];
            let bytes = fe_job::output_bytes(&self.parsed, 1).unwrap_or(u64::MAX);
            ok &= bytes <= r.len && self.put(r.addr, &vec![1u8; bytes as usize]);
        }
        if !ok {
            self.counters.errors += 1;
        }
        self.counters.jobs += 1;
        self.finished.push_back(fe::Finished {
            buffer: job.buffer,
            bytes: self.output0_bytes,
            sequence: self.sequence,
            identity: job.identity,
            timestamp_ns: due.saturating_sub(STALE_NS.load(Ordering::SeqCst)),
            // The simulated readout takes SIM_READOUT_NS after the frame starts; its EOF is that.
            end_ns: due + SIM_READOUT_NS,
        });
        self.sequence += 1;
    }
}

/// Computes PiSP front-end statistics (32x32 AWB zones, 1024-bin AGC histogram and 512 row sums,
/// 8x8 CDAF focus grid) from the rendered 16-bit little-endian RGGB Bayer frame `picture`.
fn compute_stats(picture: &[u8], fixed: &Fixed, cfg: &FeConfig, out: &mut RawStatistics) {
    *out = RawStatistics::ZERO;
    let width = usize::from(fixed.width);
    let height = usize::from(fixed.height);
    let stride = fixed.output_stride as usize;
    let qw = width / 2;
    let qh = height / 2;
    if qw == 0 || qh == 0 {
        return;
    }

    let enables = cfg.global.enables;
    let blc_on = (enables & fe_enable::BLC) != 0;
    let awb_on = (enables & fe_enable::AWB_STATS) != 0;
    let agc_on = (enables & fe_enable::AGC_STATS) != 0;
    let cdaf_on = (enables & fe_enable::CDAF_STATS) != 0;

    let blc = &cfg.blc;
    let awb = &cfg.awb_stats;
    let in_awb_bounds = |r: u32, g: u32, b: u32| -> bool {
        let ok = |v: u32, lo: u16, hi: u16| hi == 0 || (v >= u32::from(lo) && v <= u32::from(hi));
        ok(r, awb.r_lo, awb.r_hi) && ok(g, awb.g_lo, awb.g_hi) && ok(b, awb.b_lo, awb.b_hi)
    };

    let sample = |x: usize, y: usize| -> u16 {
        let Some(at) = y
            .checked_mul(stride)
            .and_then(|row| x.checked_mul(2).and_then(|col| row.checked_add(col)))
        else {
            return 0;
        };
        picture
            .get(at..at + 2)
            .map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
    };

    for qy in 0..qh {
        let y0 = 2 * qy;
        let y1 = y0 + 1;
        let zy = qy * AWB_STATS_SIZE / qh;
        let row_bucket = qy * AGC_STATS_NUM_ROW_SUMS / qh;
        let fy = qy * CDAF_STATS_SIZE / qh;
        let mut prev_y16 = 0u32;

        for qx in 0..qw {
            let x0 = 2 * qx;
            let x1 = x0 + 1;
            let mut r = sample(x0, y0);
            let mut gr = sample(x1, y0);
            let mut gb = sample(x0, y1);
            let mut b = sample(x1, y1);

            if blc_on {
                r = r.saturating_sub(blc.black_level_r);
                gr = gr.saturating_sub(blc.black_level_gr);
                gb = gb.saturating_sub(blc.black_level_gb);
                b = b.saturating_sub(blc.black_level_b);
            }

            let r = u32::from(r);
            let g = (u32::from(gr) + u32::from(gb)) / 2;
            let b = u32::from(b);

            if awb_on && in_awb_bounds(r, g, b) {
                let zx = qx * AWB_STATS_SIZE / qw;
                let z = &mut out.awb.zones[zy * AWB_STATS_SIZE + zx];
                z.r_sum = z.r_sum.saturating_add(r);
                z.g_sum = z.g_sum.saturating_add(g);
                z.b_sum = z.b_sum.saturating_add(b);
                z.counted = z.counted.saturating_add(1);
            }

            let y16 = (r + 2 * g + b) / 4;
            if agc_on {
                let bin = ((y16 >> 6) as usize).min(AGC_STATS_NUM_BINS - 1);
                out.agc.histogram[bin] = out.agc.histogram[bin].saturating_add(1);
                out.agc.row_sums[row_bucket] = out.agc.row_sums[row_bucket].saturating_add(y16);
            }

            if cdaf_on && qx > 0 {
                let diff = u64::from(y16.abs_diff(prev_y16));
                let fx = qx * CDAF_STATS_SIZE / qw;
                let slot = &mut out.cdaf.foms[fy * CDAF_STATS_SIZE + fx];
                *slot = slot.saturating_add(diff);
            }
            prev_y16 = y16;
        }
    }
}

impl FeBlock {
    /// A block on `home`'s chain, for the receiver `device`.
    #[must_use]
    pub fn on(home: Home, device: &str) -> Self {
        let block = Self::default();
        block.with(|b| {
            b.home = home;
            b.device = device.to_string();
        });
        block
    }

    fn with<R>(&self, f: impl FnOnce(&mut FeState) -> R) -> R {
        f(&mut lock(&self.0))
    }
}

impl fe::Hardware for FeBlock {
    fn hw_version(&self) -> u32 {
        0x0225_2700
    }

    fn make(&mut self, plan: &fe::Plan) -> Result<fe::Placed> {
        let bytes = u64::from(plan.buffers) * fe::slot_bytes(FE_CONFIG_BYTES as u32);
        let configs = lemnos_linux_sys::dma_buf::sealed_memfd(c"sim-fe-configs", bytes)
            .map_err(|_| Status::IO)?;
        let configs = Region::over(configs.as_fd(), FE_CONFIG)?;
        self.with(|b| {
            b.configs = Some(configs);
            b.regions.clear();
            b.buffers = (0..plan.buffers).map(|_| None).collect();
            b.output0_bytes = plan.output0_bytes;
            b.pending.clear();
            b.finished.clear();
        });
        Ok(fe::Placed { config: FE_CONFIG })
    }

    fn set_buffer(&mut self, buffer: u32, memory: BorrowedFd<'_>) -> Result<fe::Set> {
        let region = Region::over(memory, 0)?;
        self.with(|b| {
            if region.size < u64::from(b.output0_bytes) {
                return Ok(fe::Set::Refused);
            }
            let busy = b.pending.iter().any(|j| j.buffer == buffer);
            let addr = FE_MEMORY + u64::from(b.given) * REGION_SPAN;
            let Some(slot) = b.buffers.get_mut(buffer as usize) else {
                return Ok(fe::Set::Refused);
            };
            if slot.as_ref().is_some_and(|m| m.id == region.id) {
                return Ok(fe::Set::Done);
            }
            if busy {
                return Ok(fe::Set::Busy);
            }
            *slot = Some(Region { addr, ..region });
            b.given += 1;
            Ok(fe::Set::Done)
        })
    }

    fn go(&mut self, start: &fe::Start) -> Result<()> {
        // The module's rule (`crate::EXCLUSIVE`): no front end while a raw stream runs.
        self.with(|b| {
            let block = b.camera().map(|_| b.device.clone());
            b.chain().take_on(block.as_deref(), crate::FRONT_END)
        })?;
        self.with(|b| {
            let narrow = |v: u32| u16::try_from(v).map_err(|_| Status::INVALID_ARGUMENT);
            b.fixed = Some(Fixed {
                width: narrow(start.width)?,
                height: narrow(start.height)?,
                output_width: narrow(start.output_width)?,
                output_height: narrow(start.output_height)?,
                output_stride: start.output_stride,
                output_format: start.output_format,
            });
            b.picture = scene::frame16(start.output_stride as usize, b.output0_bytes as usize);
            b.started = true;
            b.sequence = 0;
            b.counters = Counters::default();
            b.real_next = None;
            match b.camera() {
                Some(camera) => {
                    b.chain().with_synth(&camera, SynthState::reset_schedule);
                }
                None => b.chain().clock.reset_schedule(),
            }
            Ok(())
        })
    }

    fn stop(&mut self) {
        self.with(|b| {
            let block = b.camera().map(|_| b.device.clone());
            b.chain().release_on(block.as_deref(), crate::FRONT_END);
            b.started = false;
            b.pending.clear();
            b.regions.clear();
            b.buffers.clear();
        });
    }

    fn write_config(&mut self, slot: u32, config: &[u8; FE_CONFIG_BYTES]) -> Result<()> {
        self.with(|b| {
            let at = u64::from(slot) * fe::slot_bytes(FE_CONFIG_BYTES as u32);
            let configs = b.configs.as_ref().ok_or(Status::NO_DEVICE)?;
            if at + FE_CONFIG_BYTES as u64 > configs.size {
                return Err(Status::INVALID_ARGUMENT);
            }
            configs
                .map
                .write_bytes(usize::try_from(at).map_err(|_| Status::IO)?, config)
                .ok_or(Status::IO)
        })
    }

    fn register(&mut self, memory: BorrowedFd<'_>) -> Result<fe::Registered> {
        let mapped = Region::over(memory, 0)?;
        self.with(|b| {
            let region = match b.regions.iter().position(Option::is_none) {
                Some(at) => at,
                None if b.regions.len() < MAX_REGIONS => {
                    b.regions.push(None);
                    b.regions.len() - 1
                }
                None => return Err(Status::NO_MEMORY),
            };
            let addr = FE_REGIONS + region as u64 * REGION_SPAN;
            let size = mapped.size;
            b.regions[region] = Some(Region { addr, ..mapped });
            Ok(fe::Registered {
                region: region as u32,
                addr,
                size,
            })
        })
    }

    fn unregister(&mut self, region: u32) -> Result<()> {
        self.with(|b| match b.regions.get_mut(region as usize) {
            Some(slot @ Some(_)) => {
                *slot = None;
                Ok(())
            }
            _ => Err(Status::NOT_FOUND),
        })
    }

    fn post(&mut self, job: &fe::Job) -> Result<()> {
        self.with(|b| b.pending.push_back(*job));
        Ok(())
    }

    fn next_finished(&mut self) -> Result<Option<fe::Finished>> {
        Ok(self.with(|b| {
            b.run();
            b.finished.pop_front()
        }))
    }

    /// The simulated block keeps no holds: every frame it finishes is taken.
    fn handed_on(&mut self, _buffer: u32) -> Result<()> {
        Ok(())
    }

    fn give_back(&mut self, _buffer: u32) -> Result<()> {
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        Ok(())
    }

    fn counters(&mut self) -> Result<Counters> {
        Ok(self.with(|b| b.counters))
    }
}

// ---------------------------------------------------------------- the back end

const BE_POOL: u64 = 0x1000_0000;
const BE_REGIONS: u64 = 0x8000_0000;

struct BePending {
    job: KernelJob,
    config: Box<[u8; BE_CONFIG_BYTES]>,
}

#[derive(Default)]
struct BeState {
    /// The pool, then what was registered; a slot let go of is `None` and is used again.
    regions: Vec<Option<Region>>,
    pending: VecDeque<BePending>,
    finished: VecDeque<be::Finished>,
    parsed: Box<BeTilesConfig>,
    sequence: u64,
    last_ns: u64,
    /// The input the luma was made from, and the luma and chroma written for it.
    input: Vec<u8>,
    luma: Vec<u8>,
    chroma: Vec<u8>,
    /// The strides and size the luma was made for: a job with a different shape converts again.
    shape: (usize, usize, usize, usize),
    /// The chain whose clock the block's finishes are stamped on.
    home: Home,
}

/// The back end's block.
#[derive(Clone, Default)]
pub struct BeBlock(Arc<Mutex<BeState>>);

impl BeState {
    /// Runs the oldest job: reads the input image the job names and writes NV12 whose luma is the
    /// input's high byte.
    fn run(&mut self) {
        let Some(BePending { job, config }) = self.pending.pop_front() else {
            return;
        };
        if self.parsed.read_from(&config[..]).is_err() {
            return;
        }
        let input = self.parsed.config.input_format;
        let output = self.parsed.config.output_format[0].image;
        let (width, height) = (usize::from(output.width), usize::from(output.height));
        let (in_stride, out_stride) = (input.stride as usize, output.stride as usize);
        let raw_len = in_stride * usize::from(input.height);
        let luma_len = out_stride * height;
        let chroma_len = out_stride * height / 2;
        // The input is read in place; it is copied into `self.input` only when it changed, so a
        // steady input (the sim's scene) costs one comparison a job, not a copy and a conversion.
        let src = find(self.regions.iter().flatten(), job.addr[0], raw_len as u64)
            .and_then(|(region, at)| region.map.as_slice().get(at..at + raw_len));
        let read = match src {
            Some(bytes) => {
                let shape = (in_stride, out_stride, width, height);
                if self.input.as_slice() != bytes || self.shape != shape {
                    self.shape = shape;
                    self.input.clear();
                    self.input.extend_from_slice(bytes);
                    self.luma.clear();
                    self.luma.resize(luma_len, 0);
                    for (src, dst) in self
                        .input
                        .chunks(in_stride)
                        .zip(self.luma.chunks_mut(out_stride))
                    {
                        // The high byte of each 16-bit pixel, a line at a time.
                        for (pixel, slot) in src
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .take(width)
                            .zip(dst.iter_mut())
                        {
                            *slot = pixel[1];
                        }
                    }
                    LUMA_CONVERSIONS.fetch_add(1, Ordering::Relaxed);
                }
                if self.chroma.len() != chroma_len {
                    self.chroma.clear();
                    self.chroma.resize(chroma_len, 128);
                }
                true
            }
            None => false,
        };
        let wrote = read
            && [
                (job.addr[addr_output(0, 0)], &self.luma[..]),
                (job.addr[addr_output(0, 1)], &self.chroma[..]),
            ]
            .into_iter()
            .all(|(addr, data)| {
                find(self.regions.iter().flatten(), addr, data.len() as u64)
                    .is_some_and(|(region, at)| region.map.write_bytes(at, data).is_some())
            });
        // A job that did not complete is a finished job with no bytes: the block flagged it.
        let bytes = if wrote { 4096 } else { 0 };
        // Timestamps strictly increase, as frame completions do. The clock moves to the stamp, so no
        // frame is stamped ahead of the clock it is read on.
        let clock = &self.home.chain().clock;
        self.last_ns = clock.now().max(self.last_ns + 1);
        clock.advance_to(self.last_ns);
        self.finished.push_back(be::Finished {
            buffer: job.buffer,
            bytes,
            sequence: self.sequence,
            identity: job.identity,
            timestamp_ns: self.last_ns,
            // The block's finish is both the frame's time and its end.
            end_ns: self.last_ns,
        });
        self.sequence += 1;
    }
}

/// How many times the back end's luma was converted from its input in this process: once per
/// input that differs from the one before it, not once per job.
pub static LUMA_CONVERSIONS: AtomicU64 = AtomicU64::new(0);

impl BeBlock {
    /// A block on `home`'s chain.
    #[must_use]
    pub fn on(home: Home) -> Self {
        let block = Self::default();
        block.with(|b| b.home = home);
        block
    }

    fn with<R>(&self, f: impl FnOnce(&mut BeState) -> R) -> R {
        f(&mut lock(&self.0))
    }

    /// Takes a region for `memory`, writable or read-only, and gives its address and size.
    fn add_region(&self, memory: BorrowedFd<'_>, writable: bool) -> Result<be::Registered> {
        let mapped = Region::over_with(memory, 0, writable)?;
        self.with(|b| {
            let region = match b.regions.iter().skip(1).position(Option::is_none) {
                Some(at) => at + 1,
                None => {
                    b.regions.push(None);
                    b.regions.len() - 1
                }
            };
            let addr = BE_REGIONS + region as u64 * REGION_SPAN;
            let size = mapped.size;
            b.regions[region] = Some(Region { addr, ..mapped });
            Ok(be::Registered {
                region: region as u32,
                addr,
                size,
            })
        })
    }
}

impl be::Hardware for BeBlock {
    fn present(&mut self) -> std::result::Result<u32, lemnos_core::Status> {
        Ok(0x0225_2700)
    }

    fn hw_version(&self) -> u32 {
        0x0225_2700
    }

    fn start(&mut self, plan: &be::Plan) -> Result<be::Placed> {
        let pool_bytes = 4096 * u64::from(plan.buffers);
        let pool = lemnos_linux_sys::dma_buf::sealed_memfd(c"sim-be-pool", pool_bytes)
            .map_err(|_| Status::IO)?;
        let pool = Region::over(pool.as_fd(), BE_POOL)?;
        self.with(|b| {
            b.regions.clear();
            b.regions.push(Some(pool));
            b.pending.clear();
            b.finished.clear();
            b.sequence = 0;
        });
        Ok(be::Placed {
            tdn: plan.tdn_bytes.map(|_| [0x4000_0000, 0x4100_0000]),
        })
    }

    fn stop(&mut self) -> bool {
        self.with(|b| {
            b.regions.clear();
            b.pending.clear();
        });
        false
    }

    fn register(&mut self, memory: BorrowedFd<'_>) -> Result<be::Registered> {
        self.add_region(memory, true)
    }

    /// A front-end buffer lent to the block: a region mapped read-only, so a job that writes into it
    /// fails as the real block's does. A file that is not a dma-buf is refused as the kernel refuses
    /// it (EINVAL, which the driver reports as `INVALID_ARGUMENT`, nothing registered; the QEMU lend
    /// check reproduces the kernel's refusal). The sim has no pin cache, so the generation keys nothing.
    fn register_lent(
        &mut self,
        memory: BorrowedFd<'_>,
        _generation: u32,
    ) -> Result<be::Registered> {
        if !lemnos_linux_sys::dma_buf::is_dma_buf(memory).map_err(|_| Status::IO)? {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.add_region(memory, false)
    }

    fn unregister(&mut self, region: u32) -> Result<()> {
        self.with(|b| match b.regions.get_mut(region as usize) {
            Some(slot @ Some(_)) if region != 0 => {
                *slot = None;
                Ok(())
            }
            _ => Err(Status::NOT_FOUND),
        })
    }

    fn post(&mut self, job: &KernelJob, config: &[u8; BE_CONFIG_BYTES]) -> Result<()> {
        self.with(|b| {
            b.pending.push_back(BePending {
                job: *job,
                config: Box::new(*config),
            });
        });
        Ok(())
    }

    fn next_finished(&mut self) -> Result<Option<be::Finished>> {
        Ok(self.with(|b| {
            b.run();
            b.finished.pop_front()
        }))
    }

    fn give_back(&mut self, _buffer: u32) -> Result<()> {
        Ok(())
    }

    fn check(&mut self) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod lent_tests {
    use super::*;
    use std::os::fd::AsFd;

    /// A lent region refuses a write, and a writable one takes it. The stand-in is a sealed memfd,
    /// which is not a dma-buf (no DMA attachment), so only the mapping's write refusal is shared
    /// with the real path: that refusal is what fails a job that writes into a lent buffer.
    #[test]
    fn a_write_into_a_lent_region_is_refused_and_a_writable_one_takes_it() {
        let memfd = lemnos_linux_sys::dma_buf::sealed_memfd(c"lent-stand-in", 4096).unwrap();
        let lent = Region::over_with(memfd.as_fd(), 0, false).unwrap();
        assert!(
            lent.map.write_bytes(0, &[1, 2, 3]).is_none(),
            "a write into a lent region is refused"
        );
        let writable = Region::over_with(memfd.as_fd(), 0, true).unwrap();
        assert!(
            writable.map.write_bytes(0, &[1, 2, 3]).is_some(),
            "the control: a writable region takes the write"
        );
    }

    /// The kernel refuses a lent file that is not a dma-buf with EINVAL and registers nothing; the
    /// stand-in refuses it the same way (`INVALID_ARGUMENT`, as the driver maps EINVAL), so the
    /// driver's refusal path runs here as it does on a board.
    #[test]
    fn a_lent_file_that_is_not_a_dma_buf_is_refused_and_nothing_is_registered() {
        let memfd = lemnos_linux_sys::dma_buf::sealed_memfd(c"lent-refused", 4096).unwrap();
        let mut block = BeBlock::default();
        let refused = be::Hardware::register_lent(&mut block, memfd.as_fd(), 1);
        assert_eq!(refused.err(), Some(Status::INVALID_ARGUMENT));
        assert!(
            block.with(|b| b.regions.iter().all(|r| r.is_none())),
            "nothing is registered for a refused lend"
        );
    }
}
