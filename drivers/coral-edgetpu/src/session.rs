//! Programs, their buffers, and runs from the job stream, over an opened chip.
//!
//! # What a run touches
//!
//! Over USB the chip reaches no memory of the host. Everything it reads is what a step sends it,
//! and everything it writes is what a step receives from it, and the driver decides both: a send
//! reads the program's own body, its scratch, or the buffer attached at one of its slots; a
//! receive writes its scratch or an attached buffer. Each range is checked when the program is
//! loaded (body and scratch) and again before every run (each slot against the buffer attached
//! there). So a run touches only its program's buffers and its result buffer, as `npu/1` asks,
//! with nothing for the chip to confine.
//!
//! # Parameters kept on the chip
//!
//! A program may carry cache steps and a token. The cache steps leave the program's parameters in
//! the chip's own memory, and the token names what they left. The session keeps the token the
//! chip holds, and runs the cache steps before a run only when it differs. Anything that may have
//! changed the chip's memory clears it: a failed run, and every open of the chip.
//!
//! # Failures
//!
//! A step whose transfer fails ends the run as [`RunStatus::Failed`], and the chip is no longer
//! trusted: [`Session::broken`] says so, and the driver opens it again from reset before the next
//! run. A run is never redone.
//!
//! # Allocation
//!
//! Loading a program allocates. A run allocates nothing: sends and receives of the stream's
//! buffers go through one staging buffer made with the session.

use lemnos_contract_npu::{
    Counters, JOB_BYTES, NpuInfo, RESULT_BYTES, RunJob, RunResult, RunStatus,
};
use lemnos_core::{Decode, Encode, Reader, Status, Writer};
use lemnos_hal::StreamEndpoint;
use lemnos_hal::blocks::StreamFrame;

use crate::program::{MAX_PROGRAM_BYTES, MAX_SLOTS, Program, Step, Target, tag};

/// Programs loaded at once.
pub const MAX_PROGRAMS: usize = 8;

/// Buffers of a stream this driver can hold.
pub const MAX_BUFFERS: u32 = 64;

/// Jobs taken in one [`Session::serve`]; the rest wait for the next.
pub const MAX_JOBS_PER_ROUND: u32 = 16;

/// The staging buffer a stream buffer's bytes pass through on their way to or from the chip.
pub const STAGING_BYTES: usize = 64 * 1024;

/// The longest job read off the queue: a longer one faults its consumer.
const LONGEST_JOB: usize = 64;

/// What carries a run's transfers to the chip: [`crate::chip::Link`] on a device, a fake in tests.
pub trait Wire {
    /// Says a send of `bytes` with `tag` follows.
    fn begin(&mut self, tag: u8, bytes: u32) -> Result<(), WireError>;
    /// Sends part of what `begin` announced.
    fn send(&mut self, data: &[u8]) -> Result<(), WireError>;
    /// Receives exactly `into.len()` bytes of output.
    fn receive(&mut self, into: &mut [u8]) -> Result<(), WireError>;
    /// Waits until the chip says scalar core interrupt `interrupt` was raised.
    fn wait(&mut self, interrupt: u8) -> Result<(), WireError>;
}

/// Why a transfer failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireError {
    /// The device is gone: the handle is dead.
    Gone,
    /// A transfer failed or timed out.
    Transfer,
    /// The chip said something that is not what the step expects.
    Protocol,
    /// The chip reported a fatal error.
    Fatal,
}

/// Why the last failed job failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// Bytes on the job queue that are not a job.
    Undecodable,
    /// A result buffer not on the stream, or not held.
    Result,
    /// An unknown program, a slot not attached, a slot range past its buffer, or an attached
    /// result buffer.
    Refused,
    /// The stream refused a read or write of an attached buffer.
    Stream,
    /// A transfer to or from the chip failed.
    Chip(WireError),
    /// The completion record could not be written.
    Completion,
}

/// A buffer attached at a slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Attached {
    buffer: u32,
    bytes: u32,
}

/// A loaded program and what is attached to it.
struct Loaded {
    program: Program,
    scratch: Vec<u8>,
    attached: [Option<Attached>; MAX_SLOTS as usize],
}

/// The programs, the stream's buffers the driver holds, and the counters, over one open of the
/// chip.
pub struct Session {
    programs: [Option<Loaded>; MAX_PROGRAMS],
    held: u64,
    sequence: u64,
    counters: Counters,
    last_failure: Option<Failure>,
    /// The chip's part in the last failed run, until a run succeeds.
    chip_fault: Option<WireError>,
    staging: Box<[u8]>,
    /// The cache token the chip holds; 0 for none known.
    cached: u64,
    broken: Option<WireError>,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    /// A session with nothing loaded. Allocates the staging buffer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            programs: Default::default(),
            held: 0,
            sequence: 0,
            counters: Counters::default(),
            last_failure: None,
            chip_fault: None,
            staging: vec![0u8; STAGING_BYTES].into_boxed_slice(),
            cached: 0,
            broken: None,
        }
    }

    /// What the block takes.
    #[must_use]
    pub const fn info() -> NpuInfo {
        NpuInfo {
            max_program_bytes: MAX_PROGRAM_BYTES,
            max_programs: MAX_PROGRAMS as u16,
            max_attached: MAX_SLOTS,
        }
    }

    pub const fn counters(&self) -> Counters {
        self.counters
    }

    pub const fn last_failure(&self) -> Option<Failure> {
        self.last_failure
    }

    /// How the chip failed the last run it failed, if no run has succeeded since. A caller's own
    /// bad job (an unknown program, a slot not attached, a buffer not on the stream) is not the
    /// chip's and does not set it.
    pub const fn chip_fault(&self) -> Option<WireError> {
        self.chip_fault
    }

    /// Why the chip is not trusted now, if a transfer failed: open it again before the next run.
    pub const fn broken(&self) -> Option<WireError> {
        self.broken
    }

    /// The chip was opened from reset: nothing is cached on it, and it is trusted again.
    pub fn opened(&mut self) {
        self.cached = 0;
        self.broken = None;
    }

    /// The buffers held, as a mask, for a session that follows this one.
    pub const fn held(&self) -> u64 {
        self.held
    }

    /// Takes over buffers a session before this one held.
    pub fn adopt(&mut self, held: u64) {
        self.held |= held;
    }

    pub fn holds(&self, buffer: u32) -> bool {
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

    /// Takes every buffer the stream has free or returned, at most one round of the stream.
    fn take_free<S: StreamEndpoint + ?Sized>(&mut self, stream: &mut S) -> Result<(), S::Error> {
        for _ in 0..stream.buffer_count() {
            let Some(buffer) = stream.next_buffer()? else {
                break;
            };
            self.set_held(buffer, true);
        }
        Ok(())
    }

    /// Gives up `buffer` if it was taken under a consumer that has gone.
    fn renew<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        buffer: u32,
    ) -> Result<(), S::Error> {
        if !self.holds(buffer) || !matches!(stream.buffer_current(buffer), Ok(false)) {
            return Ok(());
        }
        stream.publish(empty_frame(buffer))?;
        self.set_held(buffer, false);
        Ok(())
    }

    /// Whether `bytes` from the start of `buffer` are inside it.
    fn fits<S: StreamEndpoint + ?Sized>(&self, stream: &mut S, buffer: u32, bytes: u32) -> bool {
        let Some(last) = bytes.checked_sub(1) else {
            return false;
        };
        self.holds(buffer) && matches!(stream.read(buffer, last as usize, &mut [0]), Ok(true))
    }

    /// Loads the program in the first `bytes` of `buffer`, and returns its number (from 1). See
    /// [`crate::program`] for the framing. `INVALID_ARGUMENT` for a framing refused, `BUSY` when
    /// no program slot is free.
    pub fn load<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        buffer: u32,
        bytes: u32,
    ) -> Result<u32, Status> {
        if bytes == 0 || bytes > MAX_PROGRAM_BYTES {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.programs.iter().all(Option::is_some) {
            return Err(Status::BUSY);
        }
        // One copy, read once: the consumer may change the buffer meanwhile, and only the copy is
        // checked and used.
        let mut copy = vec![0u8; bytes as usize];
        self.read_buffer(stream, buffer, &mut copy)?;
        self.load_bytes(copy)
    }

    /// Copies the first `out.len()` bytes of `buffer` into `out`: a program, or a part of one.
    /// `INVALID_ARGUMENT` for a buffer the caller does not hold or bytes past it.
    pub fn read_buffer<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        buffer: u32,
        out: &mut [u8],
    ) -> Result<(), Status> {
        let bytes = u32::try_from(out.len()).map_err(|_| Status::INVALID_ARGUMENT)?;
        self.renew(stream, buffer).map_err(|_| Status::IO)?;
        self.take_free(stream).map_err(|_| Status::IO)?;
        if bytes == 0 || !self.fits(stream, buffer, bytes) {
            return Err(Status::INVALID_ARGUMENT);
        }
        if !matches!(stream.read(buffer, 0, out), Ok(true)) {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(())
    }

    /// Loads a program from the driver's own copy of its bytes, and returns its number (from 1).
    /// `INVALID_ARGUMENT` for a framing refused, `BUSY` when no program slot is free.
    pub fn load_bytes(&mut self, bytes: Vec<u8>) -> Result<u32, Status> {
        if bytes.is_empty() || bytes.len() > MAX_PROGRAM_BYTES as usize {
            return Err(Status::INVALID_ARGUMENT);
        }
        let index = self
            .programs
            .iter()
            .position(Option::is_none)
            .ok_or(Status::BUSY)?;
        let program = Program::from_vec(bytes).map_err(|_| Status::INVALID_ARGUMENT)?;
        let scratch = vec![0u8; program.header.scratch as usize];
        self.programs[index] = Some(Loaded {
            program,
            scratch,
            attached: [None; MAX_SLOTS as usize],
        });
        Ok(index as u32 + 1)
    }

    fn loaded(&mut self, program: u32) -> Result<&mut Loaded, Status> {
        let index = program_index(program).ok_or(Status::NOT_FOUND)?;
        self.programs[index].as_mut().ok_or(Status::NOT_FOUND)
    }

    /// Unloads a program and detaches its buffers. `NOT_FOUND` for an unknown program.
    pub fn unload(&mut self, program: u32) -> Result<(), Status> {
        let index = program_index(program).ok_or(Status::NOT_FOUND)?;
        let loaded = self.programs[index].take().ok_or(Status::NOT_FOUND)?;
        // A program's cached parameters stay on the chip, but no program can name them now.
        if loaded.program.header.cache_token == self.cached {
            self.cached = 0;
        }
        Ok(())
    }

    /// Attaches the first `bytes` of `buffer` as slot `slot` of `program`. A slot attached
    /// already is replaced.
    pub fn attach<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        program: u32,
        slot: u16,
        buffer: u32,
        bytes: u32,
    ) -> Result<(), Status> {
        let slots = self.loaded(program)?.program.header.slots;
        if slot >= slots || bytes == 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.renew(stream, buffer).map_err(|_| Status::IO)?;
        self.take_free(stream).map_err(|_| Status::IO)?;
        if !self.fits(stream, buffer, bytes) {
            return Err(Status::INVALID_ARGUMENT);
        }
        let loaded = self.loaded(program)?;
        loaded.attached[usize::from(slot)] = Some(Attached { buffer, bytes });
        Ok(())
    }

    /// Detaches one slot. `NOT_FOUND` for an unknown program or a slot not attached.
    pub fn detach(&mut self, program: u32, slot: u16) -> Result<(), Status> {
        let loaded = self.loaded(program)?;
        loaded
            .attached
            .get_mut(usize::from(slot))
            .and_then(Option::take)
            .map(|_| ())
            .ok_or(Status::NOT_FOUND)
    }

    /// Takes the stream's free buffers and runs the jobs waiting, over `wire`. Returns how many
    /// jobs it read. Stops early once the chip is broken: the jobs left wait for the next open.
    /// An error is the stream's. Allocates nothing.
    pub fn serve<S: StreamEndpoint + ?Sized, W: Wire + ?Sized>(
        &mut self,
        stream: &mut S,
        wire: &mut W,
        now_ns: u64,
    ) -> Result<u32, S::Error> {
        self.take_free(stream)?;
        let mut encoded = [0u8; LONGEST_JOB];
        let mut read = 0;
        while read < MAX_JOBS_PER_ROUND && self.broken.is_none() {
            let Some(len) = stream.next_job(&mut encoded)? else {
                break;
            };
            read += 1;
            let job = encoded
                .get(..len)
                .filter(|bytes| bytes.len() <= JOB_BYTES)
                .and_then(|bytes| RunJob::decode(&mut Reader::new(bytes)).ok());
            let Some(job) = job else {
                self.fault(stream, Failure::Undecodable)?;
                break;
            };
            if job.result >= stream.buffer_count() {
                self.fault(stream, Failure::Result)?;
                break;
            }
            self.renew(stream, job.result)?;
            self.take_free(stream)?;
            if !self.holds(job.result) {
                self.failed(Failure::Result);
                continue;
            }
            let outcome = self.run(stream, wire, &job);
            self.complete(stream, &job, outcome, now_ns)?;
        }
        Ok(read)
    }

    /// Faults the consumer whose job was no job, and gives up every buffer held under it.
    fn fault<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        failure: Failure,
    ) -> Result<(), S::Error> {
        self.failed(failure);
        stream.fault_consumer()?;
        for buffer in 0..MAX_BUFFERS {
            if self.holds(buffer) {
                stream.publish(empty_frame(buffer))?;
                self.set_held(buffer, false);
            }
        }
        Ok(())
    }

    fn failed(&mut self, failure: Failure) {
        self.counters.errors = self.counters.errors.saturating_add(1);
        self.last_failure = Some(failure);
        if let Failure::Chip(error) = failure {
            self.chip_fault = Some(error);
        }
    }

    /// Writes the run's record into its result buffer and publishes it.
    fn complete<S: StreamEndpoint + ?Sized>(
        &mut self,
        stream: &mut S,
        job: &RunJob,
        outcome: Result<(), (RunStatus, Failure)>,
        now_ns: u64,
    ) -> Result<(), S::Error> {
        let status = match outcome {
            Ok(()) => RunStatus::Done,
            Err((status, _)) => status,
        };
        let mut record = [0u8; RESULT_BYTES];
        let mut writer = Writer::new(&mut record);
        let encoded = RunResult { status }.encode(&mut writer).is_ok();
        let used = writer.len();
        let written = encoded && matches!(stream.write(job.result, 0, &record[..used]), Ok(true));
        let frame = StreamFrame {
            buffer: job.result,
            bytes: if written { used as u32 } else { 0 },
            sequence: self.sequence,
            identity: job.identity,
            timestamp_ns: now_ns,
            end_ns: 0,
        };
        let published = stream.publish(frame);
        if published.is_ok() {
            self.set_held(job.result, false);
            self.sequence = self.sequence.wrapping_add(1);
        }
        match outcome {
            Ok(()) if written => {
                self.counters.jobs = self.counters.jobs.saturating_add(1);
                self.chip_fault = None;
            }
            Ok(()) => self.failed(Failure::Completion),
            Err((_, failure)) => self.failed(failure),
        }
        published
    }

    /// Runs one job: checks every range against what is attached, then the cache steps if the
    /// chip does not hold this program's parameters, then the run's steps.
    fn run<S: StreamEndpoint + ?Sized, W: Wire + ?Sized>(
        &mut self,
        stream: &mut S,
        wire: &mut W,
        job: &RunJob,
    ) -> Result<(), (RunStatus, Failure)> {
        const REFUSED: (RunStatus, Failure) = (RunStatus::Refused, Failure::Refused);
        let index = program_index(job.program).ok_or(REFUSED)?;
        let held = self.held;
        let Self {
            programs,
            staging,
            cached,
            broken,
            ..
        } = self;
        let loaded = programs[index].as_mut().ok_or(REFUSED)?;
        let header = loaded.program.header;
        // Every slot attached, none of them the result buffer, every slot range inside its buffer,
        // and every attached buffer still the driver's.
        for attached in &loaded.attached[..usize::from(header.slots)] {
            let attached = attached.ok_or(REFUSED)?;
            if attached.buffer == job.result
                || attached.buffer >= MAX_BUFFERS
                || held & (1 << attached.buffer) == 0
            {
                return Err(REFUSED);
            }
        }
        for step in &loaded.program.steps {
            if let Some((slot, offset, bytes)) = step.slot_range() {
                let attached = loaded.attached[usize::from(slot)].ok_or(REFUSED)?;
                if u64::from(offset) + u64::from(bytes) > u64::from(attached.bytes) {
                    return Err(REFUSED);
                }
            }
        }

        let token = header.cache_token;
        if token != 0 && *cached != token {
            *cached = 0;
            let cache = header.cache_steps as usize;
            for step in 0..cache {
                let step = loaded.program.steps[step];
                run_step(loaded, &step, stream, wire, staging).map_err(|e| fail(e, broken))?;
            }
            *cached = token;
        }
        for step in header.cache_steps as usize..loaded.program.steps.len() {
            let step = loaded.program.steps[step];
            if let Err(e) = run_step(loaded, &step, stream, wire, staging) {
                *cached = 0;
                return Err(fail(e, broken));
            }
        }
        Ok(())
    }
}

/// A step's failure as the run's outcome. It breaks the chip whatever it was: the chip was left
/// in the middle of a run.
fn fail(failure: Failure, broken: &mut Option<WireError>) -> (RunStatus, Failure) {
    *broken = Some(match failure {
        Failure::Chip(e) => e,
        _ => WireError::Protocol,
    });
    (RunStatus::Failed, failure)
}

/// One step. The ranges were checked before the run.
fn run_step<S: StreamEndpoint + ?Sized, W: Wire + ?Sized>(
    loaded: &mut Loaded,
    step: &Step,
    stream: &mut S,
    wire: &mut W,
    staging: &mut [u8],
) -> Result<(), Failure> {
    let chip = Failure::Chip;
    match *step {
        Step::Instructions { chunk } => {
            let data = loaded.program.chunk(chunk);
            wire.begin(tag::INSTRUCTIONS, data.len() as u32)
                .map_err(chip)?;
            wire.send(data).map_err(chip)
        }
        Step::Send {
            tag,
            from,
            offset,
            bytes,
        } => {
            wire.begin(tag, bytes).map_err(chip)?;
            let (start, end) = (offset as usize, offset as usize + bytes as usize);
            match from {
                Target::Body => wire.send(&loaded.program.body[start..end]).map_err(chip),
                Target::Scratch => wire.send(&loaded.scratch[start..end]).map_err(chip),
                Target::Slot(slot) => {
                    let attached = loaded.attached[usize::from(slot)].ok_or(Failure::Refused)?;
                    let mut at = start;
                    while at < end {
                        let n = (end - at).min(staging.len());
                        let part = &mut staging[..n];
                        if !matches!(stream.read(attached.buffer, at, part), Ok(true)) {
                            return Err(Failure::Stream);
                        }
                        wire.send(part).map_err(chip)?;
                        at += n;
                    }
                    Ok(())
                }
            }
        }
        Step::Receive { to, offset, bytes } => {
            let (start, end) = (offset as usize, offset as usize + bytes as usize);
            match to {
                Target::Scratch => wire.receive(&mut loaded.scratch[start..end]).map_err(chip),
                Target::Slot(slot) => {
                    let attached = loaded.attached[usize::from(slot)].ok_or(Failure::Refused)?;
                    let mut at = start;
                    while at < end {
                        let n = (end - at).min(staging.len());
                        let part = &mut staging[..n];
                        wire.receive(part).map_err(chip)?;
                        if !matches!(stream.write(attached.buffer, at, part), Ok(true)) {
                            return Err(Failure::Stream);
                        }
                        at += n;
                    }
                    Ok(())
                }
                // Refused at load: a receive never writes the body.
                Target::Body => Err(Failure::Refused),
            }
        }
        Step::Wait { interrupt } => wire.wait(interrupt).map_err(chip),
    }
}

fn program_index(program: u32) -> Option<usize> {
    usize::try_from(program)
        .ok()?
        .checked_sub(1)
        .filter(|&i| i < MAX_PROGRAMS)
}

fn empty_frame(buffer: u32) -> StreamFrame {
    StreamFrame {
        buffer,
        bytes: 0,
        sequence: 0,
        identity: 0,
        timestamp_ns: 0,
        end_ns: 0,
    }
}
