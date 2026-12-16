//! Simulated `codec.block/1` block (`SimCodec`) for off-board testing.
//!
//! All mutable test state lives per-instance on [`crate::chain::Chain`] (found via
//! [`Home::lookup`] on the board name); nothing is shared across process instances.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use lemnos_contract_codec_block::work::Work;
use lemnos_contract_codec_block::{
    BlockInfo, BufferRef, COMPLETION_BYTES, CodecBlock, Completion, Counters, DATA_OFFSET,
    JOB_BYTES, Job, JobStatus, MAX_BLOCK_NAME, MAX_STREAM_NAME,
};
use lemnos_core::{
    Config, ConfigError, Decode, Encode, ErrorKind, Health, Key, Kind, Lifecycle, Reader, Result,
    Status, StreamHandle, Writer, driver,
};
use lemnos_hal::blocks::StreamFrame;

use crate::chain::Home;

/// Default block name reported by [`CodecBlock::block`].
pub const CODEC_BLOCK_NAME: &str = "v4l2-stateless";

/// Buffer reference slot carrying the coded bitstream.
const SLOT_SOURCE: u32 = 0;

/// Buffer reference slot carrying the decoded NV12 picture.
const SLOT_PICTURE: u32 = 1;

/// Work item tag carrying the 20-byte setup payload (5 little-endian `u32`s).
const TAG_SETUP: u32 = 1;

/// Work item tag carrying the 8-byte little-endian `u64` stamp.
const TAG_STAMP: u32 = 2;

/// Encoded byte length of a [`TAG_SETUP`] item.
const SETUP_BYTES: usize = 20;

/// Maximum work payload accepted by [`SimCodec`].
const MAX_WORK_BYTES: usize = 4096;

/// Maximum buffer references accepted per job.
const MAX_REFS: u16 = 8;

/// Maximum items accepted per job.
const MAX_ITEMS: u16 = 32;

/// Maximum stream buffers accepted by [`SimCodec`].
const MAX_BUFFERS: u32 = 8;

/// How often the job stream is polled when idle (1 ms).
const POLL_NS: u64 = 1_000_000;

/// Maximum jobs handled in a single tick before yielding.
const JOBS_PER_TICK: u32 = 8;

/// Scratch size for draining a raw job entry off the ring.
const LONGEST_JOB: usize = 4096;

/// Maximum wait for an awaited follow-up job inside the same `serve` call.
const AWAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll interval while waiting for an awaited follow-up job.
const AWAIT_POLL: Duration = Duration::from_millis(1);

/// Settings accepted by `sim-codec`.
const KEYS: &[Key] = &[Key::optional("block_name", Kind::Str)];

/// Deterministic picture byte pattern written by [`SimCodec`] at byte offset `index` for `stamp`.
#[must_use]
pub fn codec_pattern(index: usize, stamp: u64) -> u8 {
    (((index as u64).wrapping_mul(31)).wrapping_add(stamp) & 0xff) as u8
}

/// Record of one job observed by [`SimCodec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecJob {
    pub identity: u64,
    pub result: u32,
    pub refs: Vec<BufferRef>,
    pub items: Vec<(u32, Vec<u8>)>,
    pub start_code: bool,
    pub outcome: JobStatus,
}

/// Per-instance test state for [`SimCodec`], owned by [`crate::chain::Chain`].
pub struct CodecState {
    jobs: Mutex<Vec<CodecJob>>,
    stale_refresh: AtomicBool,
    await_jobs: AtomicU32,
    refuse_jobs: AtomicU32,
}

impl CodecState {
    /// Creates an empty per-instance codec state.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            jobs: Mutex::new(Vec::new()),
            stale_refresh: AtomicBool::new(false),
            await_jobs: AtomicU32::new(0),
            refuse_jobs: AtomicU32::new(0),
        }
    }

    /// Appends one recorded job.
    pub fn push_job(&self, job: CodecJob) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
    }

    /// Returns all jobs recorded so far on this instance, in order.
    #[must_use]
    pub fn jobs(&self) -> Vec<CodecJob> {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Clears all recorded jobs on this instance.
    pub fn clear_jobs(&self) {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Whether stale-refresh mode is enabled (skip per-job buffer refreshes within a `serve`).
    #[must_use]
    pub fn stale_refresh(&self) -> bool {
        self.stale_refresh.load(Ordering::SeqCst)
    }

    /// Sets stale-refresh mode for this instance.
    pub fn set_stale_refresh(&self, on: bool) {
        self.stale_refresh.store(on, Ordering::SeqCst);
    }

    /// Sets how many completions should wait in-place for the next job in the same `serve`.
    pub fn set_await_jobs(&self, count: u32) {
        self.await_jobs.store(count, Ordering::SeqCst);
    }

    /// Consumes one awaited-job slot if any remain.
    #[must_use]
    pub fn take_await_job(&self) -> bool {
        self.await_jobs
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }

    /// Sets how many subsequent jobs are refused outright with [`JobStatus::Refused`].
    pub fn set_refuse_jobs(&self, count: u32) {
        self.refuse_jobs.store(count, Ordering::SeqCst);
    }

    /// Consumes one forced-refusal slot if any remain.
    #[must_use]
    pub fn take_refuse_job(&self) -> bool {
        self.refuse_jobs
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

impl Default for CodecState {
    fn default() -> Self {
        Self::new()
    }
}

/// Simulated `codec.block/1` driver.
#[driver("sim-codec", provides = [CodecBlock])]
pub struct SimCodec {
    /// Job stream carrying `Job` requests and completion frames.
    #[needs(job)]
    jobs: StreamHandle,
    home: Home,
    block_name: String,
    held: u64,
    attached: bool,
    counters: Counters,
    work: Box<[u8]>,
    picture: Vec<u8>,
}

impl SimCodec {
    fn holds(&self, buffer: u32) -> bool {
        buffer < MAX_BUFFERS && self.held & (1 << buffer) != 0
    }

    fn set_held(&mut self, buffer: u32, held: bool) {
        if buffer < 64 {
            if held {
                self.held |= 1 << buffer;
            } else {
                self.held &= !(1 << buffer);
            }
        }
    }

    fn take_free(&mut self) -> core::result::Result<(), ErrorKind> {
        for _ in 0..self.jobs.buffer_count() {
            let Some(buffer) = self.jobs.next_buffer()? else {
                break;
            };
            self.set_held(buffer, true);
        }
        Ok(())
    }

    fn give_up_all(&mut self) -> core::result::Result<(), ErrorKind> {
        while self.held != 0 {
            let buffer = self.held.trailing_zeros();
            self.jobs.publish(StreamFrame {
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
        if self.held != 0 && !self.jobs.buffer_current(self.held.trailing_zeros())? {
            self.give_up_all()?;
        }
        if !self.attached {
            let Some(buffer) = self.jobs.next_buffer()? else {
                return Ok(false);
            };
            self.set_held(buffer, true);
            if !self.jobs.buffer_current(buffer)? {
                self.give_up_all()?;
                return Ok(false);
            }
            self.attached = true;
        }
        self.take_free()?;
        Ok(true)
    }

    /// Waits up to [`AWAIT_TIMEOUT`] for another job to appear on the ring during the same `serve`.
    fn wait_next_job(
        &mut self,
        encoded: &mut [u8],
    ) -> core::result::Result<Option<usize>, ErrorKind> {
        let deadline = Instant::now() + AWAIT_TIMEOUT;
        loop {
            if let Some(len) = self.jobs.next_job(encoded)? {
                return Ok(Some(len));
            }
            if self.held != 0 && !self.jobs.buffer_current(self.held.trailing_zeros())? {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(AWAIT_POLL);
        }
    }

    /// Parses and executes a single validated `Job`, recording a [`CodecJob`] on the instance chain.
    fn execute_job(&mut self, job: &Job) -> JobStatus {
        let forced_refuse = self.home.chain().codec.take_refuse_job();

        let mut refs = Vec::new();
        let mut items = Vec::new();
        let mut start_code = false;
        let mut status = JobStatus::Refused;

        'run: {
            let Some(len) = usize::try_from(job.work_bytes)
                .ok()
                .filter(|&n| n <= MAX_WORK_BYTES)
            else {
                break 'run;
            };
            if !matches!(self.jobs.read(job.work, 0, &mut self.work[..len]), Ok(true)) {
                break 'run;
            }
            let Some(work) = Work::parse(&self.work[..len]) else {
                break 'run;
            };
            if work.ref_count() > usize::from(MAX_REFS)
                || work.item_count() > usize::from(MAX_ITEMS)
            {
                break 'run;
            }

            refs.extend(work.refs());
            items.extend(work.items().map(|(tag, bytes)| (tag, bytes.to_vec())));

            if forced_refuse {
                break 'run;
            }

            // Every referenced buffer must be held and distinct from the result buffer.
            for r in &refs {
                if !self.holds(r.buffer)
                    || r.buffer == job.result
                    || r.offset.checked_add(r.length).is_none()
                {
                    break 'run;
                }
            }

            let Some(source) = refs.iter().find(|r| r.slot == SLOT_SOURCE) else {
                break 'run;
            };
            let Some(picture) = refs.iter().find(|r| r.slot == SLOT_PICTURE) else {
                break 'run;
            };
            let Some((_, setup)) = items.iter().find(|(tag, _)| *tag == TAG_SETUP) else {
                break 'run;
            };
            if setup.len() != SETUP_BYTES {
                break 'run;
            }
            let width = u32::from_le_bytes([setup[4], setup[5], setup[6], setup[7]]) as usize;
            let height = u32::from_le_bytes([setup[8], setup[9], setup[10], setup[11]]) as usize;
            if width == 0 || height == 0 {
                break 'run;
            }
            let Some(nv12_bytes) = width
                .checked_mul(height)
                .and_then(|n| n.checked_mul(3))
                .map(|n| n / 2)
                .filter(|&n| n > 0)
            else {
                break 'run;
            };
            if picture.length != 0 && (picture.length as usize) < nv12_bytes {
                break 'run;
            }

            let stamp = match items.iter().find(|(tag, _)| *tag == TAG_STAMP) {
                Some((_, bytes)) => {
                    let Ok(arr) = <[u8; 8]>::try_from(bytes.as_slice()) else {
                        break 'run;
                    };
                    u64::from_le_bytes(arr)
                }
                None => 0,
            };

            let mut head = [0u8; 3];
            let source_fits = source.length == 0 || source.length >= 3;
            let read_ok = source_fits
                && matches!(
                    self.jobs
                        .read(source.buffer, source.offset as usize, &mut head),
                    Ok(true)
                );
            start_code = read_ok && head == [0, 0, 1];
            if !start_code {
                break 'run;
            }

            self.picture.resize(nv12_bytes, 0);
            for (i, byte) in self.picture.iter_mut().enumerate() {
                *byte = codec_pattern(i, stamp);
            }
            if matches!(
                self.jobs
                    .write(picture.buffer, picture.offset as usize, &self.picture),
                Ok(true)
            ) {
                status = JobStatus::Done;
            }
        }

        self.home.chain().codec.push_job(CodecJob {
            identity: job.identity,
            result: job.result,
            refs,
            items,
            start_code,
            outcome: status,
        });
        status
    }

    /// Writes the completion record into `job.result`, publishes it, and updates counters.
    fn complete(
        &mut self,
        job: &Job,
        status: JobStatus,
        now_ns: u64,
    ) -> core::result::Result<(), ErrorKind> {
        let record = Completion { status, count: 0 };
        let mut bytes = [0u8; COMPLETION_BYTES];
        let mut writer = Writer::new(&mut bytes);
        let recorded = record.encode(&mut writer).is_ok()
            && matches!(self.jobs.write(job.result, 0, &bytes), Ok(true));
        let sequence = self.counters.jobs + self.counters.refused + self.counters.failed;
        self.jobs.publish(StreamFrame {
            buffer: job.result,
            bytes: if recorded { DATA_OFFSET as u32 } else { 0 },
            sequence,
            identity: job.identity,
            timestamp_ns: now_ns,
            end_ns: 0,
        })?;
        self.set_held(job.result, false);
        match status {
            JobStatus::Done => self.counters.jobs += 1,
            JobStatus::Refused => self.counters.refused += 1,
            JobStatus::Failed => self.counters.failed += 1,
        }
        Ok(())
    }

    /// Serves waiting jobs from the stream. Returns `true` when the per-tick cap was reached.
    fn serve(&mut self, now_ns: u64) -> core::result::Result<bool, ErrorKind> {
        if !self.refresh()? {
            return Ok(false);
        }
        let mut encoded = [0u8; LONGEST_JOB];
        let mut taken = 0;
        let mut pending_job: Option<usize> = None;

        while taken < JOBS_PER_TICK || pending_job.is_some() {
            let len = match pending_job.take() {
                Some(len) => len,
                None => match self.jobs.next_job(&mut encoded)? {
                    Some(len) => len,
                    None => break,
                },
            };
            taken += 1;

            let decoded = encoded.get(..len).and_then(|bytes| {
                if bytes.len() > JOB_BYTES {
                    return None;
                }
                let mut reader = Reader::new(bytes);
                let job = Job::decode(&mut reader).ok()?;
                (reader.remaining() == 0).then_some(job)
            });

            if !self.home.chain().codec.stale_refresh() && !self.refresh()? {
                return Ok(false);
            }

            let Some(job) = decoded.filter(|j| self.holds(j.work) && self.holds(j.result)) else {
                self.counters.refused += 1;
                self.jobs.fault_consumer()?;
                self.give_up_all()?;
                return Ok(false);
            };

            let status = self.execute_job(&job);
            self.complete(&job, status, now_ns)?;

            if self.home.chain().codec.take_await_job() {
                pending_job = self.wait_next_job(&mut encoded)?;
                if pending_job.is_none() {
                    break;
                }
            }
        }
        Ok(taken >= JOBS_PER_TICK)
    }
}

impl Lifecycle for SimCodec {
    type Needs = SimCodecNeeds;
    const TICKS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if let Some(name) = cfg.str("block_name")
            && (name.is_empty() || name.len() > MAX_BLOCK_NAME)
        {
            return Err(ConfigError::new("block_name", "must be 1 to 48 bytes"));
        }
        Ok(())
    }

    fn start(needs: SimCodecNeeds, cfg: &Config<'_>) -> Result<Self> {
        let block_name = cfg.str("block_name").unwrap_or(CODEC_BLOCK_NAME);
        if block_name.is_empty() || block_name.len() > MAX_BLOCK_NAME {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            jobs: needs.jobs,
            home: Home::lookup(cfg.board()),
            block_name: block_name.to_string(),
            held: 0,
            attached: false,
            counters: Counters::default(),
            work: vec![0u8; MAX_WORK_BYTES].into_boxed_slice(),
            picture: Vec::new(),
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

impl CodecBlock for SimCodec {
    fn info(&mut self) -> Result<BlockInfo> {
        Ok(BlockInfo {
            max_work_bytes: MAX_WORK_BYTES as u32,
            max_refs: MAX_REFS,
            max_items: MAX_ITEMS,
            max_read_back: 0,
            max_buffers: MAX_BUFFERS,
        })
    }

    fn block(&mut self, into: &mut [u8]) -> Result<usize> {
        let bytes = self.block_name.as_bytes();
        debug_assert!(bytes.len() <= MAX_BLOCK_NAME);
        into.get_mut(..bytes.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(bytes);
        Ok(bytes.len())
    }

    fn job_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = b"jobs";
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
