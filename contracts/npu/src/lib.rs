//! The `npu/1` contract: a neural accelerator that runs programs on buffers, given as bytes.
//!
//! Lemnos never reads or compiles a program. A caller writes the program's bytes into a buffer on
//! the job stream and calls [`Npu::load`]. The block takes those bytes and hands them to the chip,
//! and only the block's own tooling reads them. A program the block refuses is `INVALID_ARGUMENT`.
//!
//! The buffers a program runs on are attached to it by slot, with [`Npu::attach`]. Slots number
//! from 0, and the program's own tensors say which slot is which. A run is one [`RunJob`], encoded
//! with this crate's codec and posted on the stream's job queue. No socket is used per run.
//!
//! A program larger than one buffer of the stream is loaded in parts: [`Npu::load_begin`] with its
//! size, [`Npu::load_part`] for each part in order, then [`Npu::load_end`]. So the stream's buffers
//! need only hold the program's tensors, not the program. The driver keeps the parts in memory of
//! its own until the end, and checks only that whole copy.
//!
//! A run touches only the buffers attached to its program, and its result buffer. A driver enforces
//! that with the chip's memory protection, so a program can name no address outside them. The result
//! buffer must not be one of the program's attached buffers.
//!
//! Completion is a frame on the same stream. Its buffer is the job's result buffer, its `identity`
//! is the job's, and its length is one byte: the block writes a [`RunResult`] there first. Every
//! job the block reads gets exactly one completion. A job that cannot be decoded, or whose result
//! buffer is not on the stream, is a broken consumer: the block faults the stream, as it does for
//! any malformed ring.
//!
//! While a run is in flight the block owns its attached buffers and its result buffer. After the
//! run's completion is popped the consumer may write the inputs again and read the outputs, and the
//! result buffer goes back with the usual frame return.
//!
//! Units: `bytes` in bytes, `program` and `slot` are numbers the block gives out and the caller
//! names. `fourcc` and tensor shapes are the program's business, not this contract's.

#![no_std]

use lemnos_core::{Decode, Encode, Result, contract};

/// Longest stream name [`Npu::job_stream`] answers, in bytes.
pub const MAX_STREAM_NAME: usize = 32;

/// The largest result a run completes with, in bytes.
pub const RESULT_BYTES: usize = 4 + 1;

macro_rules! wire_enum {
    ($name:ident { $($variant:ident = $value:literal),* $(,)? }) => {
        impl Encode for $name {
            const SHAPE: lemnos_core::Shape = lemnos_core::Shape::U8;
            fn encode(&self, out: &mut lemnos_core::Writer<'_>) -> Result<()> {
                (*self as u8).encode(out)
            }
        }

        impl Decode<'_> for $name {
            fn decode(from: &mut lemnos_core::Reader<'_>) -> Result<Self> {
                match u8::decode(from)? {
                    $($value => Ok(Self::$variant),)*
                    _ => Err(lemnos_core::Status::INVALID_ARGUMENT),
                }
            }
        }
    };
}

/// What the block takes.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NpuInfo {
    /// The largest program [`Npu::load`] takes, in bytes.
    pub max_program_bytes: u32,
    /// Programs loaded at once.
    pub max_programs: u16,
    /// Attachment slots per program, numbered from 0.
    pub max_attached: u16,
}

/// The outcome of one run, written to the result buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RunStatus {
    /// The program ran to the end and its outputs are written.
    #[default]
    Done = 0,
    /// The run was not started: an unknown program, a slot that is not attached, or a result
    /// buffer that is attached. Nothing ran.
    Refused = 1,
    /// The chip started the run and did not finish it.
    Failed = 2,
}

wire_enum!(RunStatus { Done = 0, Refused = 1, Failed = 2 });

/// The completion's record, in the result buffer.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunResult {
    pub status: RunStatus,
}

/// One run, posted on the job stream.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunJob {
    /// The caller's name for the run. Carried to the completion, never read.
    pub identity: u64,
    /// A program from [`Npu::load`].
    pub program: u32,
    /// A buffer on the job stream, not attached to the program, for the completion's record.
    pub result: u32,
}

/// Encoded size of a [`RunJob`], in bytes. The job queue must hold jobs this large.
pub const JOB_BYTES: usize = 4 + 8 + 4 + 4;

/// Counted since the job stream was opened.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Runs completed as [`RunStatus::Done`].
    pub jobs: u64,
    /// Runs completed as [`RunStatus::Refused`] or [`RunStatus::Failed`].
    pub errors: u64,
}

#[contract("npu", version = 1, kind = "compute")]
pub trait Npu {
    #[method(1)]
    fn info(&mut self) -> Result<NpuInfo>;
    /// The name to open the job stream by, as UTF-8 into `into`, returning its length. `into`
    /// holds at least [`MAX_STREAM_NAME`] bytes.
    #[method(2)]
    fn job_stream(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// Loads the program in the first `bytes` of `buffer` on the job stream, and returns its
    /// number. The buffer is the caller's again when this returns. `INVALID_ARGUMENT` for a
    /// program too large, or one the chip refuses. `BUSY` when no program slot is free.
    #[method(3)]
    fn load(&mut self, buffer: u32, bytes: u32) -> Result<u32>;
    /// Unloads a program, and detaches all its buffers. `NOT_FOUND` for an unknown program.
    #[method(4)]
    fn unload(&mut self, program: u32) -> Result<()>;
    /// Attaches the first `bytes` of `buffer` on the job stream as slot `slot` of `program`.
    /// `NOT_FOUND` for an unknown program. `INVALID_ARGUMENT` for a slot past the last, a buffer
    /// that is not on the stream, or bytes past the buffer.
    #[method(5)]
    fn attach(&mut self, program: u32, slot: u16, buffer: u32, bytes: u32) -> Result<()>;
    /// Detaches one slot. `NOT_FOUND` for an unknown program or a slot not attached.
    #[method(6)]
    fn detach(&mut self, program: u32, slot: u16) -> Result<()>;
    #[method(7)]
    fn counters(&mut self) -> Result<Counters>;
    /// Starts assembling a program of `bytes` bytes for this caller, for a program larger than
    /// one buffer of the job stream: its parts come with [`load_part`](Self::load_part) and it is
    /// loaded with [`load_end`](Self::load_end). A second `load_begin` from the same caller drops
    /// its unfinished assembly. `INVALID_ARGUMENT` for 0 bytes or more than
    /// [`NpuInfo::max_program_bytes`]. `BUSY` when every place for an assembly is taken (there is
    /// one for each program slot). An assembly goes with the caller that began it.
    #[method(8)]
    #[added]
    fn load_begin(&mut self, bytes: u32) -> Result<()>;
    /// Appends the first `bytes` of `buffer` on the job stream to this caller's assembly. Parts
    /// come in order. The buffer is the caller's again when this returns. `NOT_FOUND` when the
    /// caller has no assembly. `INVALID_ARGUMENT` for a buffer not on the stream, bytes past the
    /// buffer, or bytes past the assembly's size.
    #[method(9)]
    #[added]
    fn load_part(&mut self, buffer: u32, bytes: u32) -> Result<()>;
    /// Loads this caller's assembled program, as [`load`](Self::load) does, and returns its
    /// number. The assembly is gone after this, whatever it answers. `NOT_FOUND` when the caller
    /// has no assembly. `INVALID_ARGUMENT` when fewer bytes were appended than it was begun with,
    /// or for a program the chip refuses. `BUSY` when no program slot is free.
    #[method(10)]
    #[added]
    fn load_end(&mut self) -> Result<u32>;
}

/// Programs being assembled from parts ([`Npu::load_begin`]), one per caller, for a driver to hold.
#[cfg(feature = "assembly")]
pub mod assembly {
    extern crate alloc;

    use alloc::vec::Vec;
    use lemnos_core::{CallerId, Result, Status};

    /// One caller's program so far.
    struct Assembly {
        caller: CallerId,
        bytes: Vec<u8>,
        filled: usize,
    }

    /// At most `N` assemblies at once, one per caller.
    pub struct Assemblies<const N: usize> {
        places: [Option<Assembly>; N],
    }

    impl<const N: usize> Default for Assemblies<N> {
        fn default() -> Self {
            Self {
                places: [const { None }; N],
            }
        }
    }

    impl<const N: usize> Assemblies<N> {
        /// Starts `caller`'s assembly of `bytes` bytes, dropping any it had. Allocates the bytes.
        ///
        /// # Errors
        ///
        /// `INVALID_ARGUMENT` for 0 bytes or more than `max`, `BUSY` with every place taken.
        pub fn begin(&mut self, caller: CallerId, bytes: u32, max: u32) -> Result<()> {
            if bytes == 0 || bytes > max {
                return Err(Status::INVALID_ARGUMENT);
            }
            self.drop_caller(caller);
            let place = self
                .places
                .iter_mut()
                .find(|place| place.is_none())
                .ok_or(Status::BUSY)?;
            *place = Some(Assembly {
                caller,
                bytes: alloc::vec![0; bytes as usize],
                filled: 0,
            });
            Ok(())
        }

        /// Appends `bytes` bytes to `caller`'s assembly: `read` fills the slice it is given from
        /// the caller's buffer, and its error is the answer. Nothing is appended when it fails.
        ///
        /// # Errors
        ///
        /// `NOT_FOUND` with no assembly, `INVALID_ARGUMENT` past its size, or `read`'s error.
        pub fn part(
            &mut self,
            caller: CallerId,
            bytes: u32,
            read: impl FnOnce(&mut [u8]) -> Result<()>,
        ) -> Result<()> {
            let assembly = self
                .places
                .iter_mut()
                .flatten()
                .find(|a| a.caller == caller)
                .ok_or(Status::NOT_FOUND)?;
            let end = assembly
                .filled
                .checked_add(bytes as usize)
                .filter(|&end| end <= assembly.bytes.len())
                .ok_or(Status::INVALID_ARGUMENT)?;
            read(&mut assembly.bytes[assembly.filled..end])?;
            assembly.filled = end;
            Ok(())
        }

        /// Takes `caller`'s assembly: its bytes when every one was appended.
        ///
        /// # Errors
        ///
        /// `NOT_FOUND` with no assembly, `INVALID_ARGUMENT` when it is not full (it is dropped).
        pub fn end(&mut self, caller: CallerId) -> Result<Vec<u8>> {
            let place = self
                .places
                .iter_mut()
                .find(|place| place.as_ref().is_some_and(|a| a.caller == caller))
                .ok_or(Status::NOT_FOUND)?;
            let assembly = place.take().ok_or(Status::NOT_FOUND)?;
            if assembly.filled != assembly.bytes.len() {
                return Err(Status::INVALID_ARGUMENT);
            }
            Ok(assembly.bytes)
        }

        /// Drops `caller`'s assembly, if it has one: for a caller that has gone.
        pub fn drop_caller(&mut self, caller: CallerId) {
            for place in &mut self.places {
                if place.as_ref().is_some_and(|a| a.caller == caller) {
                    *place = None;
                }
            }
        }
    }
}
