//! Taking a frame stream: the descriptors arrive once, and after that frames come off the shared
//! rings with no socket involved.
//!
//! The rings, the buffer pool, the holds and the doorbell are the shm family's: the client maps
//! them with the shm crates, which need no `unsafe` here. What only the operating system can do is
//! the rest: receiving the descriptors, and telling the kernel around each CPU access to a dma-buf.
//! So those are the [`StreamPlatform`] trait, and the program brings the implementation: on Linux,
//! `lemnos-linux-stream`.
//!
//! A consumer reads frames, and on a stream its contract has it fill it also writes buffers: a
//! job's input image, a configuration. Such a stream is taken writable
//! ([`Session::open_stream_writable`](crate::Session::open_stream_writable)); every other is
//! mapped read-only for its frames, so a frame can't be scribbled on by mistake.

use std::fmt::Debug;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lemnos_wire::Planes;
use lemnos_wire::ring::{
    Consumer, FrameInfo, Layout, Mapping, RingError, STATE_CLOSED, STATE_DEVICE_FAILED,
    STATE_FAULT, STATE_OPEN, producer, reason as wire_reason,
};
use shm_ring::WriteMap;
use shm_ring_buffers::{BufferIndex, Held, NextBatch};
use shm_ring_holds::Marks;

use crate::error::Error;
use crate::holds::Hold;

/// What a stream's buffers are in: one shared pool of memfd memory, or a dma-buf of its own for
/// each buffer's plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryKind {
    SharedMemory,
    DmaBuf,
}

/// One plane of one buffer, as the stream holds it: the descriptor its bytes are in, where they
/// start in it, and how much memory there is. A region is lent for as long as the stream is, and
/// the same for every frame that is in that buffer.
#[derive(Debug, Clone, Copy)]
pub struct Region<'a> {
    /// The descriptor: a memfd of the shared pool, or a dma-buf. Borrowed; the stream closes it.
    /// `try_clone` keeps it past the stream, and then only the memory stays alive, not the
    /// protection on it (see the stream docs in `docs/streams.md`).
    pub fd: BorrowedFd<'a>,
    /// What `fd` is.
    pub kind: MemoryKind,
    /// The pool index of this plane: buffer × planes + plane. The same number the ring's frames
    /// name.
    pub index: u32,
    /// Where the plane starts in `fd`.
    pub offset: u64,
    /// The bytes the stream's contract may use in the plane: the buffer's length, or the plane's.
    pub payload_bytes: u64,
    /// The memory from `offset` that really exists: a shared pool's stride (up to the next buffer)
    /// or a dma-buf's whole size, which a heap may round up. At least `payload_bytes`.
    pub allocated_bytes: u64,
    /// Slack past the payload that a device importing the buffer must be given: the board's
    /// per-stream `tail_bytes` key, dma-bufs only, 0 when it is left out.
    pub tail_bytes: u64,
    /// Whether `fd` allows a writable mapping. On a mapped stream this is probed at open; on a
    /// stream taken with [`Session::open_stream_unmapped`](crate::Session::open_stream_unmapped)
    /// it is read from the descriptor's access mode and seals, with no mapping (see
    /// `docs/streams.md` for what that can and can't tell). The stream maps it writable only when
    /// it was taken with [`Session::open_stream_writable`](crate::Session::open_stream_writable).
    pub writable: bool,
}

/// What the stream knows about one pool index, probed at open.
#[derive(Debug, Clone, Copy)]
struct Slot {
    writable: bool,
    allocated: u64,
    /// Whether the descriptor is a dma-buf (the platform's answer; a memfd is not).
    dma_buf: bool,
}

/// The one kind of access a platform brackets for the kernel on a dma-buf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// How a stream reaches the operating system.
pub trait StreamPlatform: Debug + Send + Sync {
    /// Reads from `socket` into `buf`, appending any descriptors that arrived to `fds`. Returns
    /// the bytes read, 0 at end of file, and the socket's own timeout applies. Implementors own
    /// what they append from the moment they append it.
    fn recv_with_descriptors(
        &self,
        socket: BorrowedFd<'_>,
        buf: &mut [u8],
        fds: &mut Vec<OwnedFd>,
    ) -> io::Result<usize>;

    /// Whether `fd` allows a writable shared mapping, decided from the descriptor alone, without
    /// mapping it. Used only for an unmapped stream's `Region::writable`. The default says
    /// `false`, which is the safe answer where the platform can't tell.
    fn writable_descriptor(&self, fd: BorrowedFd<'_>) -> bool {
        let _ = fd;
        false
    }

    /// Whether `fd` is a dma-buf (a platform's descriptor kind), so a stream of them can be lent. The
    /// default says `false`: a platform that can't tell has no lend. A memfd is never a dma-buf.
    fn is_dma_buf(&self, fd: BorrowedFd<'_>) -> bool {
        let _ = fd;
        false
    }

    /// Tells the kernel the CPU is starting (`begin`) or has finished an access of `access` to the
    /// dma-buf `fd`, so a device whose memory isn't cache-coherent sees what was written and the
    /// CPU sees what the device wrote. Called only for the buffers of a stream of dma-bufs, around
    /// each access: a frame is bracketed from when it is taken until it is released, and a write or
    /// read is bracketed around its copy. Nothing is done by default, which is right for memory a
    /// device doesn't share.
    fn dma_sync(&self, fd: BorrowedFd<'_>, access: Access, begin: bool) -> io::Result<()> {
        let _ = (fd, access, begin);
        Ok(())
    }

    /// Waits until `fd` (the stream's doorbell) is readable, or `timeout` passes. Returns `true`
    /// when it is readable. `false` when the time is up, or when a signal interrupted the wait: the
    /// caller then looks at the ring and waits again with what is left of its own deadline, so an
    /// implementation returns early on `EINTR` and must not restart the full timeout. An error is
    /// one the wait can't recover from (a descriptor that failed or hung up).
    fn wait_readable(&self, fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool>;

    /// The stream's wait: as [`wait_readable`](Self::wait_readable) on `doorbell`, and watching
    /// `connection` as well, a copy of the socket the stream was taken on, for its hang-up. Says
    /// [`Woke::ConnectionGone`] when that socket is hung up (the daemon went, killed or stopped, or
    /// the session ended the connection), so a reader asleep here, making no other call, learns
    /// the stream is over. Nothing is read from `connection`: what the daemon sends on it is the
    /// session's.
    ///
    /// The default waits on the doorbell alone, for a platform that can't wait on two
    /// descriptors: its streams then learn of a lost connection only from the end word, which a
    /// killed daemon never writes. The Linux platform watches both.
    fn wait_frame(
        &self,
        doorbell: BorrowedFd<'_>,
        connection: BorrowedFd<'_>,
        timeout: Duration,
    ) -> io::Result<Woke> {
        let _ = connection;
        Ok(if self.wait_readable(doorbell, timeout)? {
            Woke::Ready
        } else {
            Woke::TimedOut
        })
    }
}

/// What [`StreamPlatform::wait_frame`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Woke {
    /// The doorbell is readable: something is in the stream to look at.
    Ready,
    /// The time passed, or a signal cut the wait short.
    TimedOut,
    /// The socket the stream was taken on is hung up. The stream is over: it isn't restored on
    /// another connection.
    ConnectionGone,
}

/// What the ring held next: a frame, a job's end, or the reader's hold limit reached (a frame the
/// reader could not hold, skipped: see [`Error::StreamAtLimit`]).
enum Taken {
    Frame(HeldFrame),
    JobEnd { identity: u64, reason: JobReason },
    AtLimit,
}

/// One frame taken from a stream, held until it's given back with [`FrameStream::release`]. Only
/// [`FrameStream`] can make one, and it can't be cloned, so a frame is given back once.
#[derive(Debug)]
pub struct HeldFrame {
    buffer: u32,
    bytes: u32,
    sequence: u64,
    identity: u64,
    timestamp_ns: u64,
    end_ns: u64,
    reason: u32,
    /// The buffers of the frame, held while this lives: their marks go when it is dropped.
    _held: Held<Marks<WriteMap>>,
}

impl HeldFrame {
    /// The buffer the frame is in, as the producer numbers it.
    #[must_use]
    pub const fn buffer(&self) -> u32 {
        self.buffer
    }

    /// When the frame ended on the monotonic clock, when the producer stamped it (its end of
    /// frame, or the block's finish); 0 when it did not. Never a guess from the start.
    #[must_use]
    pub const fn end_ns(&self) -> u64 {
        self.end_ns
    }

    /// Why the job failed, for a result the block flagged bad; `None` for a result.
    #[must_use]
    pub fn failure(&self) -> Option<JobReason> {
        (self.reason != wire_reason::NONE).then(|| JobReason::from_code(self.reason))
    }

    /// The frame's length, across its planes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.bytes as usize
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.bytes == 0
    }

    #[must_use]
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    #[must_use]
    pub const fn identity(&self) -> u64 {
        self.identity
    }

    /// `CLOCK_MONOTONIC` nanoseconds, or 0 when the producer had no time for the frame.
    #[must_use]
    pub const fn timestamp_ns(&self) -> u64 {
        self.timestamp_ns
    }
}

/// Why a stream ended, as its ring's end word says. The host writes the word once, when it ends the
/// stream, so what is read here is final: the same stream never runs again (open it again for a
/// new one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamEnd {
    /// The host ended the stream: a stop, a close, or the host going away.
    Closed,
    /// The stream ended because this consumer broke the rules.
    ConsumerFault,
    /// The stream ended because the device producing it failed.
    DeviceFailed,
    /// The stream ended with a code this build does not know (a newer host wrote it). It is ended,
    /// kind unknown: never read it as running.
    Unknown(u32),
}

impl StreamEnd {
    /// The end of a stream from its end word, or `None` while the word says it runs.
    #[must_use]
    pub const fn from_code(code: u32) -> Option<Self> {
        Some(match code {
            STATE_OPEN => return None,
            STATE_CLOSED => Self::Closed,
            STATE_FAULT => Self::ConsumerFault,
            STATE_DEVICE_FAILED => Self::DeviceFailed,
            other => Self::Unknown(other),
        })
    }

    /// The end word's value, as the C API reports it.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Closed => STATE_CLOSED,
            Self::ConsumerFault => STATE_FAULT,
            Self::DeviceFailed => STATE_DEVICE_FAILED,
            Self::Unknown(code) => code,
        }
    }
}

impl core::fmt::Display for StreamEnd {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Closed => f.write_str("the stream ended: the host closed it"),
            Self::ConsumerFault => f.write_str("the stream ended: this consumer broke its rules"),
            Self::DeviceFailed => f.write_str("the stream ended: the device producing it failed"),
            Self::Unknown(code) => write!(f, "the stream ended (end code {code}, kind unknown)"),
        }
    }
}

/// What the stream's producing device is doing, as the host says it. The stream stays attached
/// through a stall: frames resume on the same attachment when the device is back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProducerState {
    /// The device works (or the host says nothing: an older host, or none had a stall to report).
    Running,
    /// The device failed and the host is retrying it. `since_ns` is `CLOCK_MONOTONIC` nanoseconds
    /// of the failure. Why is the stall's reason: the device's reason text while it stands, and
    /// [`DeviceEntry::last_stall`](crate::DeviceEntry::last_stall) with this `since_ns`, which
    /// is kept after the device recovers.
    Retrying { since_ns: u64 },
    /// The device has stopped because a consumer holds what it needs (every buffer of the stream,
    /// held or not yet read) and has held it past the driver's bound. Nothing is failing on the
    /// device's side: the stall ends when the consumer gives buffers back. `since_ns` is as for
    /// [`ProducerState::Retrying`]; a stall that turns from one into the other keeps it.
    HeldByConsumer { since_ns: u64 },
    /// A state this build does not know, passed through as its number: not running.
    Unknown(u32),
}

/// The producer state a ring's producer words carry.
fn producer_state(state: u64, since_ns: u64) -> ProducerState {
    match state {
        producer::RUNNING => ProducerState::Running,
        producer::RETRYING => ProducerState::Retrying { since_ns },
        producer::HELD => ProducerState::HeldByConsumer { since_ns },
        other => ProducerState::Unknown(other as u32),
    }
}

/// Whether what the caller gave the producing device survived its stall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Carried {
    /// The same driver instance recovered by itself: what it was given is still there.
    Kept,
    /// The host bound the device again as a new driver instance: select, configure and start again.
    Lost,
}

/// Why a job ended without a result. Each is one word in a reply ([`JobReason::word`]); a code this
/// build does not know is [`JobReason::Unknown`], with its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobReason {
    /// The block ran the job and flagged the result bad.
    Failed,
    /// The job's time ran out, or the stream stopped with it in flight.
    Timeout,
    /// The job named a buffer that was not lent to it.
    NotLent,
    /// A lent buffer's frame identity is not the job's identity.
    IdentityMismatch,
    /// A lent buffer's size or stride does not fit the block's input.
    SizeOrStride,
    /// The block is wedged: only a board restart frees it.
    Wedged,
    /// The job names a buffer that is held or in use.
    Busy,
    /// The job's configuration record is refused.
    BadConfig,
    /// A code this build does not know. Its number is kept, and it is never read as a known
    /// reason: a reader prints it as `unknown job-end reason N`.
    Unknown(u32),
}

impl core::fmt::Display for JobReason {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Unknown(code) => write!(f, "unknown job-end reason {code}"),
            known => f.write_str(known.word()),
        }
    }
}

impl JobReason {
    /// The reason a wire code names.
    #[must_use]
    pub const fn from_code(code: u32) -> Self {
        match code {
            wire_reason::FAILED => Self::Failed,
            wire_reason::TIMEOUT => Self::Timeout,
            wire_reason::NOT_LENT => Self::NotLent,
            wire_reason::IDENTITY_MISMATCH => Self::IdentityMismatch,
            wire_reason::SIZE_OR_STRIDE => Self::SizeOrStride,
            wire_reason::WEDGED => Self::Wedged,
            wire_reason::BUSY => Self::Busy,
            wire_reason::BAD_CONFIG => Self::BadConfig,
            other => Self::Unknown(other),
        }
    }

    /// The wire code.
    #[must_use]
    pub const fn code(self) -> u32 {
        match self {
            Self::Failed => wire_reason::FAILED,
            Self::Timeout => wire_reason::TIMEOUT,
            Self::NotLent => wire_reason::NOT_LENT,
            Self::IdentityMismatch => wire_reason::IDENTITY_MISMATCH,
            Self::SizeOrStride => wire_reason::SIZE_OR_STRIDE,
            Self::Wedged => wire_reason::WEDGED,
            Self::Busy => wire_reason::BUSY,
            Self::BadConfig => wire_reason::BAD_CONFIG,
            Self::Unknown(code) => code,
        }
    }

    /// The one word a reply names a known reason by. An unknown code has no word: print it with
    /// its number, through `Display`.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::Unknown(_) => "unknown",
            known => wire_reason::word(known.code()),
        }
    }
}

/// What a wait on a stream found: a frame, nothing within the time, a change of the producer, or
/// the end.
#[derive(Debug)]
pub enum Next {
    /// A job ended without a result: a refusal, or a timeout. The consumer that posted the job
    /// holds nothing for it and should release whatever it held for `identity`. Counted by
    /// [`FrameStream::job_ends`].
    JobEnded { identity: u64, reason: JobReason },
    /// The producer failed and is being retried, or is held up by its consumer (the state says
    /// which). Returned once for each failure the reader sees, and again when a standing stall
    /// changes between the two,
    /// when no frame is pending (frames from before it come first), then [`Next::TimedOut`]
    /// continues while it lasts. Never an end.
    Stalled(ProducerState),
    /// The producer is back, returned once after a [`Next::Stalled`] and before the first frame
    /// after it.
    Resumed { state: Carried },
    /// A frame, to give back with [`FrameStream::release`] (or by dropping it).
    Frame(HeldFrame),
    /// The time passed with the stream still running and no frame.
    TimedOut,
    /// The reader holds as many buffers as its ticket granted (what it asked for, or the default
    /// of two when it asked for none, clamped to `reader_held_max` and to what the producer
    /// leaves), and a frame came that it could not hold: that frame
    /// is skipped and counted in [`FrameStream::skipped`]. Nothing is read until the reader gives
    /// one of its held frames back with [`FrameStream::release`] (or by dropping it).
    AtLimit,
    /// The stream ended and every frame it had is read.
    Ended(StreamEnd),
}

/// What a frame start says: see [`FrameStream::next_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartState {
    /// The frame began and is being written into the buffer.
    Started,
    /// The frame that began will not be published.
    Abandoned,
}

/// A frame announced at its start, before it is published: [`FrameStream::next_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameStart {
    /// The buffer the frame is written into.
    pub buffer: u32,
    /// The sequence the frame is published with.
    pub sequence: u64,
    /// The frame's start, `CLOCK_MONOTONIC` nanoseconds.
    pub start_ns: u64,
    pub state: StartState,
}

/// What [`FrameStream::next_or_start`] found: what [`FrameStream::next_or_end`] finds, or a frame
/// start announced before its frame.
#[derive(Debug)]
pub enum Waited {
    /// What a wait on the stream found, as [`FrameStream::next_or_end`] returns it.
    Next(Next),
    /// A frame start: see [`FrameStream::next_start`] for what it says and how it ends.
    Started(FrameStart),
}

/// The consumer's end of a stream. A malformed peer is an error here and only here.
#[derive(Debug)]
pub struct FrameStream {
    /// The producer's edges this reader has looked at, and whether it was told of a stall.
    seen_edges: u64,
    told_stalled: bool,
    /// A frame taken while the reader was told of a stall, held back because the producer was
    /// found back after the take: `Resumed` went first, and this frame is the next thing given.
    held_back: Option<HeldFrame>,
    device: u32,
    name: String,
    consumer: Consumer,
    /// Whether the buffers are dma-bufs, each its own descriptor, around which each access is
    /// bracketed for the kernel.
    dma: bool,
    /// Whether the buffers were mapped to be written too.
    writable: bool,
    /// Each buffer's planes: one, unless the stream's buffers are a descriptor per plane.
    planes: Planes,
    /// Each pool index's descriptor facts, probed at open.
    slots: Box<[Slot]>,
    /// The producer's working set, as the answer gave it.
    working: u32,
    /// Job ends the reader has passed over in [`FrameStream::try_next`] and `next_frame`.
    job_ends: u64,
    /// Whether the frames are job results (`StreamKind::JobDriven`), as the answer gave it.
    job_driven: bool,
    /// Whether the host agreed the frame-starts part: only then are the frame ring's start records
    /// read.
    starts: bool,
    /// The sequence of the last frame this reader was given: a start at or below it has ended
    /// with its frame (frames are published in rising sequence), so it is not said.
    delivered: Option<u64>,
    platform: Arc<dyn StreamPlatform>,
    /// A copy of the socket the stream was taken on, watched (never read) in the stream's wait:
    /// its hang-up ends the stream. `None` for a stream built without one.
    connection: Option<OwnedFd>,
    /// The stream's wait found that socket hung up: the stream is over, closed.
    connection_gone: bool,
    /// The session's record that this stream is open. Dropping the stream without closing it
    /// queues the close.
    hold: Option<Hold>,
}

/// The most descriptors one answer brings: a stream with a descriptor per buffer, at its limit.
pub(crate) const MAX_DESCRIPTORS: usize =
    (lemnos_wire::HANDLE_DESCRIPTORS_BEFORE + lemnos_wire::MAX_HANDLE_BUFFERS) as usize;

/// What each pool index's descriptor allows, and how big its memory is, before the stream is
/// attached. A shared pool is one descriptor, probed once; a read-only descriptor is one a
/// writable mapping of it fails on, which is the answer a writer needs.
fn probe(
    fds: &[OwnedFd],
    layout: Layout,
    lengths: &[u32],
    shared: bool,
    writable_of: &dyn Fn(BorrowedFd<'_>) -> bool,
    dma_of: &dyn Fn(BorrowedFd<'_>) -> bool,
) -> Result<Box<[Slot]>, Error> {
    let descs = layout.pool_descs(shared, lengths);
    let mut seen: [Option<Slot>; 256] = [None; 256];
    let mut out = Vec::with_capacity(descs.len());
    for desc in &descs {
        let known = match seen.get(usize::from(desc.descriptor)).copied().flatten() {
            Some(slot) => slot,
            None => {
                let fd = fds
                    .get(lemnos_wire::ring::fds::BUFFERS + usize::from(desc.descriptor))
                    .ok_or(Error::Stream(RingError::BadLayout))?;
                let slot = Slot {
                    dma_buf: dma_of(fd.as_fd()),
                    writable: writable_of(fd.as_fd()),
                    // A shared pool's buffers sit a stride apart; a dma-buf's memory is its size.
                    allocated: if shared {
                        layout.stride()
                    } else {
                        desc.size.max(size_of(fd.as_fd()))
                    },
                };
                seen[usize::from(desc.descriptor)] = Some(slot);
                slot
            }
        };
        out.push(known);
    }
    Ok(out.into_boxed_slice())
}

/// Whether `fd`, a sealed memfd, allows a writable shared mapping, by mapping it writable and
/// unmapping it again, so nothing is kept. A descriptor that is not a sealed memfd (a dma-buf)
/// is never writable by this probe: the platform's reading of its access mode decides for those.
fn writable_fd(fd: BorrowedFd<'_>) -> bool {
    fd.try_clone_to_owned()
        .ok()
        .and_then(|owned| WriteMap::new(owned).ok())
        .is_some()
}

/// The size of `fd` as the kernel reports it, or 0 when it can't say.
fn size_of(fd: BorrowedFd<'_>) -> u64 {
    fd.try_clone_to_owned()
        .ok()
        .and_then(|owned| std::fs::File::from(owned).metadata().ok())
        .map_or(0, |meta| meta.len())
}

impl FrameStream {
    /// Builds the stream from what the answer carried: the descriptors in the order of
    /// [`lemnos_wire::ring::fds`] and then the pool's buffers, the layout, and each buffer's
    /// planes. `shared` says the pool is one descriptor; otherwise each plane of each buffer is its
    /// own dma-buf. Any failure closes every descriptor.
    ///
    /// On an unmapped stream nothing of the buffers is mapped, so `writable` is read from each
    /// descriptor by the platform, and the consumer is attached with [`Mapping::Unmapped`].
    pub(crate) fn new(
        device: u32,
        name: &str,
        (layout, planes, working, job_driven, max_held): (Layout, Planes, u32, bool, u32),
        shared: bool,
        fds: Vec<OwnedFd>,
        mapping: Mapping,
        platform: Arc<dyn StreamPlatform>,
    ) -> Result<Self, Error> {
        let lengths: &[u32] = if planes.count() == 1 {
            &[]
        } else {
            planes.lengths()
        };
        let layout = layout.checked().map_err(Error::Stream)?;
        let dma_of = |fd: BorrowedFd<'_>| platform.is_dma_buf(fd);
        let slots = match mapping {
            Mapping::Unmapped => {
                let by_platform = |fd: BorrowedFd<'_>| platform.writable_descriptor(fd);
                probe(&fds, layout, lengths, shared, &by_platform, &dma_of)?
            }
            Mapping::ReadOnly | Mapping::Writable => {
                // A sealed memfd (a shared pool) is probed by mapping it. A dma-buf can't be
                // sealed, so that probe always refuses it; the platform reads its access mode.
                let either =
                    |fd: BorrowedFd<'_>| writable_fd(fd) || platform.writable_descriptor(fd);
                probe(&fds, layout, lengths, shared, &either, &dma_of)?
            }
        };
        let writable = mapping == Mapping::Writable;
        if writable && slots.iter().any(|slot| !slot.writable) {
            return Err(Error::StreamBuffersReadOnly);
        }
        let consumer = Consumer::attach_held(fds, layout, lengths, shared, mapping, max_held)
            .map_err(Error::Stream)?;
        Ok(Self {
            seen_edges: 0,
            told_stalled: false,
            held_back: None,
            device,
            name: name.to_string(),
            consumer,
            working,
            job_ends: 0,
            job_driven,
            starts: false,
            delivered: None,
            dma: !shared,
            writable,
            planes,
            slots,
            platform,
            connection: None,
            connection_gone: false,
            hold: None,
        })
    }

    /// Watches `connection`, a copy of the socket the stream was taken on, in the stream's wait.
    pub(crate) fn with_connection(mut self, connection: Option<OwnedFd>) -> Self {
        self.connection = connection;
        self
    }

    /// Reads the frame ring's start records: the session agreed the frame-starts part.
    pub(crate) fn with_starts(mut self, agreed: bool) -> Self {
        self.starts = agreed;
        self
    }

    /// Rings the host's job doorbell after each post the producer may sleep for (the job-bell
    /// part).
    pub(crate) fn with_job_bell(mut self, bell: Option<shm_ring_doorbell::Bell>) -> Self {
        if let Some(bell) = bell {
            self.consumer.jobs().set_bell(bell);
        }
        self
    }

    /// Whether this stream's job posts ring the host: it gave a job doorbell.
    #[must_use]
    pub fn jobs_ring(&self) -> bool {
        self.consumer.jobs_ring()
    }

    /// Ties the stream to the session's record of it, so that dropping it queues its close.
    pub(crate) fn with_hold(mut self, hold: Hold) -> Self {
        self.hold = Some(hold);
        self
    }

    /// Ends the hold: the stream is being closed explicitly, which the session sends itself.
    pub(crate) fn release_hold(&self) {
        if let Some(hold) = &self.hold {
            hold.release();
        }
    }

    /// Whether the buffers' memory is mapped in this process. A stream taken with
    /// [`Session::open_stream_unmapped`](crate::Session::open_stream_unmapped) isn't: its frames
    /// have no bytes here ([`bytes`](Self::bytes) and [`plane`](Self::plane) are empty), and
    /// [`read`](Self::read) and [`write`](Self::write) are refused. Its frames, lengths and
    /// [`plane_len`](Self::plane_len) are all there, and so are its regions.
    #[must_use]
    pub const fn is_mapped(&self) -> bool {
        self.consumer.mapped()
    }

    /// Each buffer's planes: one, unless the stream's buffers are a descriptor per plane.
    /// [`write`](Self::write) and [`read`](Self::read) address a buffer's planes end to end.
    #[must_use]
    pub const fn planes(&self) -> &Planes {
        &self.planes
    }

    /// Whether each buffer is a dma-buf of its own (a stream of dma-bufs). Frames read the same
    /// either way.
    #[must_use]
    pub const fn has_buffer_handles(&self) -> bool {
        self.dma
    }

    /// Whether every buffer is a dma-buf, as the platform tells each descriptor at open. Only a stream
    /// of dma-bufs can be lent to another device (a memfd can't: the kernel refuses it). `false` for a
    /// stream with no buffers.
    #[must_use]
    pub fn buffers_are_dma_bufs(&self) -> bool {
        !self.slots.is_empty() && self.slots.iter().all(|slot| slot.dma_buf)
    }

    #[must_use]
    pub const fn device(&self) -> u32 {
        self.device
    }

    /// The length of each buffer, as the stream was opened with.
    #[must_use]
    pub const fn buffer_len(&self) -> usize {
        self.consumer.layout().buffer_bytes as usize
    }

    /// How many buffers the stream has.
    #[must_use]
    pub const fn buffer_count(&self) -> u32 {
        self.consumer.layout().buffers
    }

    /// The producer's working set: how many buffers it holds in its own hands when it asks for
    /// its next one, as the board file declares it (`docs/streams.md`, "The margin").
    #[must_use]
    pub const fn working(&self) -> u32 {
        self.working
    }

    /// Whether the stream's frames are the results of jobs this consumer posted. A job-driven
    /// stream never replaces an unread frame: the margin does not apply (`docs/streams.md`,
    /// "The guarantee").
    #[must_use]
    pub const fn job_driven(&self) -> bool {
        self.job_driven
    }

    /// How many frames this reader may fall behind before it loses one: `buffers - 1 - working`
    /// (`docs/streams.md`, "The margin"). 0 when the stream has no such room.
    #[must_use]
    pub const fn margin(&self) -> u32 {
        self.buffer_count()
            .saturating_sub(1)
            .saturating_sub(self.working)
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub const fn layout(&self) -> &Layout {
        self.consumer.layout()
    }

    /// Whether the stream is still running: the opposite of [`end`](Self::end) being set.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.end().is_none()
    }

    /// Why the stream ended, or `None` while it runs. One atomic load, no allocation. Frames the
    /// ring still holds when the stream ends can be read after this says it ended.
    ///
    /// The end word is the daemon's, and a daemon that is killed never writes it. So the stream
    /// also ends, [`StreamEnd::Closed`], once its wait finds the socket it was taken on hung up
    /// (see [`next_or_end`](Self::next_or_end)): the end word set says that the daemon ended it,
    /// and its absence never says the daemon is there.
    #[must_use]
    pub fn end(&self) -> Option<StreamEnd> {
        StreamEnd::from_code(self.consumer.state())
            .or(self.connection_gone.then_some(StreamEnd::Closed))
    }

    /// What the stream's producing device is doing now. Atomic loads, no allocation, and always
    /// readable, including right after the open: a consumer that attaches during a stall reads
    /// it here before any wait.
    #[must_use]
    pub fn producer(&self) -> ProducerState {
        self.consumer
            .producer()
            .map_or(ProducerState::Running, |words| {
                producer_state(words.state, words.since_ns)
            })
    }

    /// A sentence for a person about the stream's end, or `None` while it runs: for example
    /// "stream frames of device 3 ended: the device producing it failed". Allocates; call it
    /// when reporting, not per frame.
    #[must_use]
    pub fn end_message(&self) -> Option<String> {
        let end = self.end()?;
        let why = match end {
            StreamEnd::Closed => "the host closed it".to_string(),
            StreamEnd::ConsumerFault => "this consumer broke its rules".to_string(),
            StreamEnd::DeviceFailed => "the device producing it failed".to_string(),
            StreamEnd::Unknown(code) => format!("end code {code}, kind unknown"),
        };
        Some(format!(
            "stream {} of device {} ended: {why}",
            self.name, self.device
        ))
    }

    /// The pool index of plane `plane` of `buffer`.
    fn index(&self, buffer: u32, plane: u32) -> Option<u32> {
        buffer
            .checked_mul(self.planes.count())?
            .checked_add(plane)
            .filter(|_| plane < self.planes.count())
    }

    /// Brackets the access of every plane of `index`'s buffer for the kernel, on a stream of
    /// dma-bufs. A failure changes nothing about where the bytes are, so it isn't one here. An
    /// unmapped stream makes no CPU access, so it is never bracketed.
    fn sync_plane(&self, index: u32, access: Access, begin: bool) {
        if !self.dma || !self.consumer.mapped() {
            return;
        }
        if let Some((fd, _)) = self.consumer.descriptor(BufferIndex(index)) {
            let _ = self.platform.dma_sync(fd, access, begin);
        }
    }

    /// The next frame, if one has arrived. Never waits and allocates nothing.
    ///
    /// A frame lost before the reader got to it is passed over, not reported as nothing: a frame
    /// pending behind the losses comes back in this same call. So `None` means that no frame is
    /// pending, and a caller that sleeps on the stream's doorbell afterwards sleeps only with
    /// nothing to read (`docs/streams.md`, "Waiting on the doorbell"). The losses are counted in
    /// [`skipped`](Self::skipped).
    ///
    /// At the reader's hold limit a frame is skipped and this returns
    /// [`Error::StreamAtLimit`], not `None`: the reader has to give a frame back before it can
    /// read on.
    pub fn try_next(&mut self) -> Result<Option<HeldFrame>, Error> {
        if let Some(frame) = self.held_back.take() {
            return Ok(Some(frame));
        }
        loop {
            match self.take()? {
                Some(Taken::Frame(frame)) => return Ok(Some(frame)),
                Some(Taken::JobEnd { .. }) => self.job_ends += 1,
                Some(Taken::AtLimit) => return Err(Error::StreamAtLimit),
                None => return Ok(None),
            }
        }
    }

    /// The job ends this reader passed over in [`try_next`](Self::try_next) and
    /// [`next_frame`](Self::next_frame). A reader that wants each end, with its reason, uses
    /// [`next_or_end`](Self::next_or_end), which returns [`Next::JobEnded`].
    #[must_use]
    pub const fn job_ends(&self) -> u64 {
        self.job_ends
    }

    /// Takes the next thing in the ring: a frame, held, or a job's end. `None` when none is
    /// pending. Lost entries are passed over, as `try_next` describes.
    fn take(&mut self) -> Result<Option<Taken>, Error> {
        let planes = self.planes.count();
        let buffer_bytes = self.layout().buffer_bytes as usize;
        let taken = loop {
            match self.consumer.frames_mut().next() {
                NextBatch::Frame(batch) => {
                    let info =
                        FrameInfo::decode(batch.meta).ok_or(Error::Stream(RingError::Broken))?;
                    let timestamp_ns = batch.time.as_nanos();
                    let first = batch
                        .held
                        .buffer(0)
                        .ok_or(Error::Stream(RingError::Broken))?;
                    let buffer = first.0 / planes;
                    let held = batch.held;
                    if info.bytes as usize > buffer_bytes {
                        return Err(Error::Stream(RingError::Broken));
                    }
                    self.delivered = Some(info.sequence);
                    break Some(Taken::Frame(HeldFrame {
                        buffer,
                        bytes: info.bytes,
                        sequence: info.sequence,
                        identity: info.identity,
                        timestamp_ns,
                        end_ns: info.end_ns,
                        reason: info.reason,
                        _held: held,
                    }));
                }
                NextBatch::NoBuffers(entry) => {
                    // A job's end: no buffer, and a reason that says why there is no result.
                    let info =
                        FrameInfo::decode(entry.meta).ok_or(Error::Stream(RingError::Broken))?;
                    if info.reason == wire_reason::NONE || info.bytes != 0 {
                        return Err(Error::Stream(RingError::Broken));
                    }
                    break Some(Taken::JobEnd {
                        identity: info.identity,
                        reason: JobReason::from_code(info.reason),
                    });
                }
                NextBatch::Empty => break None,
                // Lost before this reader read them, and counted by the reader: look again for the
                // frame parked behind them, or for nothing.
                NextBatch::Skipped(_) => {}
                // A frame the reader could not hold, skipped by the ring: the reader is at its limit
                // and has to give a frame back. Named, not passed over as nothing.
                NextBatch::Limited => break Some(Taken::AtLimit),
                NextBatch::PoolChanged { .. } | NextBatch::CutOff => {
                    return Err(Error::Stream(RingError::Broken));
                }
            }
        };
        if let Some(Taken::Frame(frame)) = taken.as_ref() {
            // The frame is read in place from here until it is given back.
            for plane in 0..planes {
                self.sync_plane(frame.buffer * planes + plane, Access::Read, true);
            }
        }
        Ok(taken)
    }

    /// Whether this stream says when a frame begins: the host agreed the frame-starts part and the
    /// stream's ring carries the records. A producer that never announces a start (any but a
    /// receiver that knows its buffer at the frame's start) still gives none; see
    /// [`next_start`](Self::next_start).
    #[must_use]
    pub fn starts_offered(&self) -> bool {
        self.starts && self.consumer.has_starts()
    }

    /// The next frame start the producer announced, or `None` when none is waiting. No wait, no
    /// allocation, and nothing to give back: a start holds no buffer.
    ///
    /// A [`StartState::Started`] start says the producer is writing the frame `sequence` into
    /// `buffer` now, from `start_ns`; read what has landed with [`read`](Self::read) (the rows a
    /// consumer works out from the start time and its line time), and the frame itself comes later
    /// through [`try_next`](Self::try_next) with the same buffer and sequence. A start ends one of
    /// three ways: that frame is published; a [`StartState::Abandoned`] start with the same buffer
    /// and sequence comes; or, as a backstop, a frame or a start with a higher sequence comes, or
    /// the stream reports a stall ([`Next::Stalled`]) or ends. Frames are published in rising
    /// sequence, so none of those leaves the start pending. Until the frame is published the buffer
    /// is the producer's: the bytes read from it are a frame being written.
    pub fn next_start(&mut self) -> Option<FrameStart> {
        if !self.starts {
            return None;
        }
        loop {
            let record = self.consumer.starts_mut()?.next_record()?;
            let state = match record.state {
                lemnos_wire::ring::starts::STARTED => StartState::Started,
                lemnos_wire::ring::starts::ABANDONED => StartState::Abandoned,
                // A state this build does not know: passed over.
                _ => continue,
            };
            if record.buffer >= self.layout().buffers {
                continue;
            }
            // Its frame was given already: the start ended with it.
            if state == StartState::Started
                && self.delivered.is_some_and(|last| record.sequence <= last)
            {
                continue;
            }
            return Some(FrameStart {
                buffer: record.buffer,
                sequence: record.sequence,
                start_ns: record.start_ns,
                state,
            });
        }
    }

    /// How many frames this stream's reader was too late for, in total: frames overwritten in the
    /// ring, or whose buffers the producer took back, before a read got to them. A reader that
    /// keeps up never counts one. [`try_next`](Self::try_next) and [`next_frame`](Self::next_frame)
    /// pass them over and count them here.
    #[must_use]
    pub fn skipped(&self) -> u64 {
        self.consumer.frames().missed()
    }

    /// The next frame, or `None` after `timeout` passes or the host ends the stream. `None` does
    /// not say which: [`next_or_end`](Self::next_or_end) does, and so does [`end`](Self::end)
    /// afterwards.
    ///
    /// The wait is on the stream's doorbell and lasts at most `timeout` in all: a signal that
    /// interrupts a sleep ends it early, and the ring is looked at again with what is left of the
    /// time. An error from the wait itself is returned as an error, never as no frame.
    pub fn next_frame(&mut self, timeout: Duration) -> Result<Option<HeldFrame>, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next_or_end(left)? {
                Next::Frame(frame) => return Ok(Some(frame)),
                Next::TimedOut | Next::Ended(_) => return Ok(None),
                Next::AtLimit => return Err(Error::StreamAtLimit),
                // A job's end is not a frame, and a change of the producer is not one either: the
                // wait goes on.
                Next::JobEnded { .. } => self.job_ends += 1,
                Next::Stalled(_) | Next::Resumed { .. } => {}
            }
        }
    }

    /// The next frame, or why there is none: [`Next::TimedOut`] after `timeout` with the stream
    /// running, [`Next::Stalled`] and [`Next::Resumed`] once for each change of the producer's
    /// state, [`Next::Ended`] once the stream has ended. Frames already in the ring when the stream
    /// ends are all delivered first; `Ended` comes only when none is left. Waits as
    /// [`next_frame`](Self::next_frame) does, and allocates nothing.
    pub fn next_or_end(&mut self, timeout: Duration) -> Result<Next, Error> {
        match self.wait(timeout, false)? {
            Waited::Next(next) => Ok(next),
            // Not asked for, so never found: a wait without starts reads none.
            Waited::Started(_) => Ok(Next::TimedOut),
        }
    }

    /// As [`next_or_end`](Self::next_or_end), and a frame start too: a reader blocked here is
    /// woken by a start as by a frame, and is given the start ([`Waited::Started`]) before its
    /// frame. One wait on the stream's doorbell covers both: the host rings it for each.
    ///
    /// Starts are returned in the order they were announced, ahead of what the frame ring has,
    /// so a start comes before its frame. A start at or below the sequence of the last frame
    /// this reader was given is over (it ended with that frame) and is passed over; an
    /// [`StartState::Abandoned`] one is always given. The rest of a start's life is as
    /// [`next_start`](Self::next_start) says. On a stream that offers no starts
    /// ([`starts_offered`](Self::starts_offered) false) this is `next_or_end`. No allocation.
    ///
    /// # Errors
    ///
    /// As [`next_or_end`](Self::next_or_end).
    pub fn next_or_start(&mut self, timeout: Duration) -> Result<Waited, Error> {
        self.wait(timeout, true)
    }

    /// The wait of [`next_or_end`](Self::next_or_end), with frame starts when `starts`.
    fn wait(&mut self, timeout: Duration, starts: bool) -> Result<Waited, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            // The frame held back behind a `Resumed`: taken before anything after it.
            if let Some(frame) = self.held_back.take() {
                return Ok(Waited::Next(Next::Frame(frame)));
            }
            // The end is read before the ring: a frame published before the end is then in the
            // ring when the end is seen, so it is not passed over.
            let end = self.end();
            // Back, before any frame after the stall: the first one is then known as new.
            if end.is_none()
                && let Some(state) = self.back_from_stall()
            {
                return Ok(Waited::Next(Next::Resumed { state }));
            }
            // A start before the frame ring: it was announced before its frame was published.
            if starts && let Some(start) = self.next_start() {
                return Ok(Waited::Started(start));
            }
            match self.take()? {
                Some(Taken::Frame(frame)) => {
                    // The look above can come just before the host marks the producer back and
                    // publishes: the frame is then after the stall, and `Resumed` goes first. The
                    // host marks it back before it publishes, so a look after the take sees it.
                    if let Some(state) = self.back_from_stall() {
                        self.held_back = Some(frame);
                        return Ok(Waited::Next(Next::Resumed { state }));
                    }
                    return Ok(Waited::Next(Next::Frame(frame)));
                }
                Some(Taken::JobEnd { identity, reason }) => {
                    return Ok(Waited::Next(Next::JobEnded { identity, reason }));
                }
                Some(Taken::AtLimit) => return Ok(Waited::Next(Next::AtLimit)),
                None => {}
            }
            if let Some(end) = end {
                return Ok(Waited::Next(Next::Ended(end)));
            }
            if let Some(words) = self.consumer.producer()
                && words.edges != self.seen_edges
            {
                self.seen_edges = words.edges;
                if words.state != producer::RUNNING {
                    self.told_stalled = true;
                    // From the words just read, not read again: the producer may be back by now,
                    // and the stall reported is the one these words show, with its start.
                    return Ok(Waited::Next(Next::Stalled(producer_state(
                        words.state,
                        words.since_ns,
                    ))));
                }
                // A stall that began and ended unseen: nothing to say.
                self.told_stalled = false;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(Waited::Next(Next::TimedOut));
            }
            self.sleep_for_frame(left, starts)?;
        }
    }

    /// Whether a reader told of a stall finds the producer back now: a new edge, and running. If
    /// so it is no longer stalled, and this says what the producer kept.
    fn back_from_stall(&mut self) -> Option<Carried> {
        if !self.told_stalled {
            return None;
        }
        let words = self.consumer.producer()?;
        if words.edges == self.seen_edges || words.state != producer::RUNNING {
            return None;
        }
        self.seen_edges = words.edges;
        self.told_stalled = false;
        Some(if words.recovery == producer::KEPT {
            Carried::Kept
        } else {
            Carried::Lost
        })
    }

    /// Sleeps on the doorbell for at most `timeout`, unless a frame (or, with `starts`, a frame
    /// start) is already there. The doorbell is armed first and the ring is looked at once more,
    /// so a frame or start published before the sleep is not slept through. The doorbell is
    /// disarmed on every way out.
    fn sleep_for_frame(&mut self, timeout: Duration, starts: bool) -> Result<(), Error> {
        self.consumer.doorbell().arm();
        if self.frame_waiting() || (starts && self.start_waiting()) {
            self.consumer.doorbell().disarm();
            return Ok(());
        }
        let doorbell = self.consumer.doorbell();
        let woke = match &self.connection {
            Some(connection) => {
                self.platform
                    .wait_frame(doorbell.as_fd(), connection.as_fd(), timeout)
            }
            None => self
                .platform
                .wait_readable(doorbell.as_fd(), timeout)
                .map(|_| Woke::Ready),
        };
        self.consumer.doorbell().disarm();
        match woke.map_err(|error| Error::StreamWait(error.kind()))? {
            Woke::ConnectionGone => self.connection_gone = true,
            Woke::Ready | Woke::TimedOut => {}
        }
        Ok(())
    }

    /// Whether the frame-starts field has a record the reader has not looked at yet (one
    /// [`next_start`](Self::next_start) may still pass over: it is then read, and not waited on
    /// again).
    fn start_waiting(&self) -> bool {
        self.starts
            && self
                .consumer
                .starts()
                .is_some_and(lemnos_wire::ring::StartReader::pending)
    }

    /// Whether the ring has an entry the reader has not looked at yet, or the stream has ended.
    fn frame_waiting(&self) -> bool {
        let frames = self.consumer.frames();
        frames.pending() > 0
            || frames.end() != 0
            || self
                .consumer
                .producer()
                .is_some_and(|words| words.edges != self.seen_edges)
    }

    /// The bytes of a frame this stream handed out. On a stream whose buffers are several
    /// planes this is the first plane's part of the frame: read each with
    /// [`plane`](Self::plane). A frame from another stream reads as whatever its numbers fall
    /// on here, and within this stream's memory. Empty on an unmapped stream.
    ///
    /// **Unchecked.** The slice is not checked against reuse: a frame whose reader was cut off can
    /// have its buffer written over while the slice is kept. Use [`read_bytes`](Self::read_bytes),
    /// which reports [`Error::StreamTorn`] instead, for bytes that are used or kept.
    #[must_use]
    pub fn bytes(&self, frame: &HeldFrame) -> &[u8] {
        self.plane(frame, 0)
    }

    /// The bytes of the held frame that are in plane `plane` of its buffer. The planes hold the
    /// frame's bytes end to end, so a plane past the frame's length is empty, and one it ends in
    /// is cut there. Empty for a plane the buffers don't have, and on an unmapped stream
    /// ([`is_mapped`](Self::is_mapped)). On a stream of one plane this is
    /// [`bytes`](Self::bytes).
    ///
    /// **Unchecked**, as [`bytes`](Self::bytes) is. [`read_plane`](Self::read_plane) is the checked
    /// form, and [`plane_checked`](Self::plane_checked) checks at the call.
    #[must_use]
    pub fn plane(&self, frame: &HeldFrame, plane: u32) -> &[u8] {
        if !self.consumer.mapped() {
            return &[];
        }
        let Some(index) = self.index(frame.buffer, plane) else {
            return &[];
        };
        let held = self.plane_len(frame, plane);
        self.consumer
            .frames()
            .pool()
            .bytes(BufferIndex(index))
            .and_then(|bytes| bytes.get(..held))
            .unwrap_or(&[])
    }

    /// Uses the bytes of the held frame's plane `plane` in place, and then checks that the frame's
    /// buffer was not reused while `read` ran. `read` gets the plane's bytes, as
    /// [`plane`](Self::plane) gives them, and returns a value of its own. If the buffer was reused,
    /// that value is dropped and `Err(StreamTorn)` is returned: the bytes were not the frame's, and
    /// nothing is returned as good. An unmapped stream, or a plane the stream does not have, gives
    /// `read` an empty slice, as [`plane`](Self::plane) does.
    ///
    /// # Errors
    ///
    /// [`Error::StreamTorn`] if the buffer was reused while `read` ran.
    pub fn read_plane<T>(
        &self,
        frame: &HeldFrame,
        plane: u32,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, Error> {
        let length = self.plane_len(frame, plane);
        let mut read = Some(read);
        let Some(index) = self.plane_index(frame, plane) else {
            return Ok((read.take().expect("taken once"))(&[]));
        };
        match frame._held.read(index, |bytes| {
            (read.take().expect("taken once"))(bytes.get(..length).unwrap_or(&[]))
        }) {
            Some(Ok(value)) => Ok(value),
            Some(Err(_)) => Err(Error::StreamTorn {
                buffer: frame.buffer,
            }),
            None => Ok((read.take().expect("taken once"))(&[])),
        }
    }

    /// The bytes of the held frame's plane `plane`, checked at this call: `Err(StreamTorn)` if the
    /// buffer was already reused, so the bytes are not the frame's. This is the form for a caller
    /// that hands the bytes out as a pointer: the check is at hand-out, and nothing after the call
    /// is checked. The stream's reader is cut off before its buffers can be reused under it, and
    /// its next call on the stream says so. Empty on an unmapped stream.
    ///
    /// # Errors
    ///
    /// [`Error::StreamTorn`] if the buffer was already reused.
    pub fn plane_checked<'a>(&self, frame: &'a HeldFrame, plane: u32) -> Result<&'a [u8], Error> {
        let length = self.plane_len(frame, plane);
        let Some(index) = self.plane_index(frame, plane) else {
            return Ok(&[]);
        };
        match frame._held.current(index) {
            Some(Ok(bytes)) => Ok(bytes.get(..length).unwrap_or(&[])),
            Some(Err(_)) => Err(Error::StreamTorn {
                buffer: frame.buffer,
            }),
            None => Ok(&[]),
        }
    }

    /// The checked form of [`bytes`](Self::bytes): the first plane, through
    /// [`read_plane`](Self::read_plane).
    ///
    /// # Errors
    ///
    /// [`Error::StreamTorn`] if the buffer was reused while `read` ran.
    pub fn read_bytes<T>(
        &self,
        frame: &HeldFrame,
        read: impl FnOnce(&[u8]) -> T,
    ) -> Result<T, Error> {
        self.read_plane(frame, 0, read)
    }

    /// The index of the held frame's plane `plane` in the frame's own holds: the frame's buffers
    /// are held in plane order, so the index is the plane. `None` for an unmapped stream, a plane
    /// the stream does not have, or a frame whose holds do not name that plane's buffer.
    fn plane_index(&self, frame: &HeldFrame, plane: u32) -> Option<usize> {
        if !self.consumer.mapped() || plane >= self.planes.count() {
            return None;
        }
        let index = self.index(frame.buffer, plane)?;
        (frame._held.buffer(plane as usize)? == BufferIndex(index)).then_some(plane as usize)
    }

    /// The bytes of the held frame that are in plane `plane` of its buffer: the length
    /// [`plane`](Self::plane) returns, without touching any mapping, so it works on a stream
    /// taken with [`Session::open_stream_unmapped`](crate::Session::open_stream_unmapped). 0 for
    /// a plane past the frame's end, and for a plane the stream doesn't have.
    #[must_use]
    pub fn plane_len(&self, frame: &HeldFrame, plane: u32) -> usize {
        if plane >= self.planes.count() {
            return 0;
        }
        let (Some(start), Some(length)) = (
            self.planes.offset(plane),
            self.planes.lengths().get(plane as usize),
        ) else {
            return 0;
        };
        let held = (frame.bytes as usize).saturating_sub(start);
        if held < *length as usize {
            held
        } else {
            *length as usize
        }
    }

    /// The memory of each buffer and plane: the descriptor, where it starts, and what it allows.
    /// `None` for a buffer or plane the stream doesn't have. Lives as long as the stream; see
    /// [`Region`] for the rules that apply to a copy of the descriptor.
    #[must_use]
    pub fn region(&self, buffer: u32, plane: u32) -> Option<Region<'_>> {
        let index = self.index(buffer, plane)?;
        let (fd, desc) = self.consumer.descriptor(BufferIndex(index))?;
        let slot = self.slots.get(index as usize)?;
        let payload = *self.planes.lengths().get(plane as usize)?;
        Some(Region {
            fd,
            kind: if self.dma {
                MemoryKind::DmaBuf
            } else {
                MemoryKind::SharedMemory
            },
            index,
            offset: desc.offset,
            payload_bytes: u64::from(payload),
            allocated_bytes: slot.allocated,
            tail_bytes: 0,
            writable: slot.writable,
        })
    }

    /// The pool page's descriptor, read-only, dup'd: with the descriptors of [`region`](Self::region)
    /// it is everything another reader of this pool needs (see `shm_ring_buffers::PoolView::attach`).
    /// That reader holds no reader slot, so it can read frames it is given but must not mark them;
    /// its protection against reuse is only the hold this stream's frames have. Once this stream
    /// is closed, a copy keeps the memory alive but nothing protects it from reuse.
    pub fn pool_page(&self) -> io::Result<OwnedFd> {
        self.consumer.pool_page().try_clone()
    }

    /// The pool's generation, as the host stamped its page: it changes whenever the host makes a
    /// new pool for this stream (a reopen, a mode change that reallocates). A lease with an older
    /// generation is on a pool that is gone.
    #[must_use]
    pub fn generation(&self) -> u32 {
        self.consumer.frames().pool().generation()
    }

    /// The descriptor of `buffer`, on a stream whose buffers are a descriptor each (dma-bufs),
    /// for handing the buffer to something else that takes memory that way: a GPU importing a
    /// frame, an encoder. On a stream whose buffers are in planes this is plane 0's; see
    /// [`plane_handle`](Self::plane_handle). `None` for a stream of shared memory, whose buffers
    /// have no descriptor of their own, and for a buffer the stream doesn't have.
    ///
    /// The descriptor stays the stream's and closes with it; clone it
    /// ([`BorrowedFd::try_clone_to_owned`]) to keep the memory past that. Whatever is handed the
    /// buffer is under the same rule as a write: a frame is the consumer's from when it is taken
    /// until it is released, and a buffer the consumer fills is its own only until it posts the
    /// job that names it.
    #[must_use]
    pub fn buffer_handle(&self, buffer: u32) -> Option<BorrowedFd<'_>> {
        self.plane_handle(buffer, 0)
    }

    /// The descriptor of plane `plane` of `buffer`, as [`buffer_handle`](Self::buffer_handle)
    /// lends plane 0. `None` for a plane the buffers don't have, and for a stream of shared
    /// memory.
    #[must_use]
    pub fn plane_handle(&self, buffer: u32, plane: u32) -> Option<BorrowedFd<'_>> {
        if !self.dma {
            return None;
        }
        self.region(buffer, plane).map(|region| region.fd)
    }

    /// Whether the stream was taken to be filled ([`Session::open_stream_writable`]), so that
    /// [`write`](Self::write) works.
    ///
    /// [`Session::open_stream_writable`]: crate::Session::open_stream_writable
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        self.writable
    }

    /// Refuses a buffer the stream doesn't have, and a range that isn't inside the buffer.
    fn check(&self, buffer: u32, offset: usize, len: usize) -> Result<(), Error> {
        let layout = self.layout();
        if buffer >= layout.buffers {
            return Err(Error::Stream(RingError::BadBuffer));
        }
        let inside = offset
            .checked_add(len)
            .is_some_and(|end| end <= layout.buffer_bytes as usize);
        if inside {
            Ok(())
        } else {
            Err(Error::Stream(RingError::BadLength))
        }
    }

    /// Copies `data` into `buffer` at `offset`: a job's input image, a configuration, a
    /// program. Only on a stream taken with [`Session::open_stream_writable`]; on any other it
    /// is [`Error::StreamReadOnly`]. A buffer the stream doesn't have, or a range that isn't
    /// inside the buffer, is refused and nothing is written. Never waits and allocates nothing.
    ///
    /// The memory is shared with the producer, and nothing here knows which buffer is whose at
    /// the moment: the stream's contract does. Write a buffer before posting the job that names
    /// it, and not again until that job has completed; never write a frame the producer may
    /// still be filling. The producer takes nothing in a buffer on trust, so a write at the
    /// wrong time costs the writer its own result and nothing else.
    ///
    /// On a stream of dma-bufs the kernel is told around the copy, so a device that is handed
    /// the buffer next sees what was written.
    ///
    /// [`Session::open_stream_writable`]: crate::Session::open_stream_writable
    pub fn write(&mut self, buffer: u32, offset: usize, data: &[u8]) -> Result<(), Error> {
        if !self.consumer.mapped() {
            return Err(Error::StreamUnmapped);
        }
        if !self.writable {
            return Err(Error::StreamReadOnly);
        }
        self.check(buffer, offset, data.len())?;
        let (mut at, mut left, mut from) = (offset, data.len(), 0);
        let mut written = true;
        while left > 0 {
            let (plane, place, room) = self
                .planes
                .locate(at)
                .ok_or(Error::Stream(RingError::BadLength))?;
            let take = left.min(room);
            let index = self
                .index(buffer, plane)
                .ok_or(Error::Stream(RingError::BadBuffer))?;
            let part = data.get(from..from + take);
            self.sync_plane(index, Access::Write, true);
            written &= match (part, self.consumer.fills()) {
                (Some(part), Some(fills)) => fills
                    .bytes_mut(BufferIndex(index))
                    .and_then(|bytes| bytes.get_mut(place..place + take))
                    .map(|dst| dst.copy_from_slice(part))
                    .is_some(),
                _ => false,
            };
            self.sync_plane(index, Access::Write, false);
            at += take;
            left -= take;
            from += take;
        }
        if written {
            Ok(())
        } else {
            Err(Error::Stream(RingError::BadLength))
        }
    }

    /// Copies from `buffer` at `offset` into `out`, for a buffer that isn't a frame: what a
    /// job left in a buffer the consumer named (a program's outputs, say). A frame is read in
    /// place with [`read_plane`](Self::read_plane). Refused as [`write`](Self::write) is for a buffer or
    /// a range the stream doesn't have. Never waits and allocates nothing.
    ///
    /// The copy is checked for a reuse during it: `Err(StreamTorn)` then, and `out` is not the
    /// buffer's. A buffer already reused before the call is not reported, since this consumer
    /// holds no frame in it.
    pub fn read(&self, buffer: u32, offset: usize, out: &mut [u8]) -> Result<(), Error> {
        if !self.consumer.mapped() {
            return Err(Error::StreamUnmapped);
        }
        self.check(buffer, offset, out.len())?;
        let (mut at, mut left, mut to) = (offset, out.len(), 0);
        let mut copied = true;
        while left > 0 {
            let (plane, place, room) = self
                .planes
                .locate(at)
                .ok_or(Error::Stream(RingError::BadLength))?;
            let take = left.min(room);
            let index = self
                .index(buffer, plane)
                .ok_or(Error::Stream(RingError::BadBuffer))?;
            self.sync_plane(index, Access::Read, true);
            // Copied under the check: a buffer reused while it is copied is torn, not copied as good.
            let copy = self
                .consumer
                .frames()
                .pool()
                .read(BufferIndex(index), |bytes| {
                    match (bytes.get(place..place + take), out.get_mut(to..to + take)) {
                        (Some(source), Some(into)) => {
                            into.copy_from_slice(source);
                            true
                        }
                        _ => false,
                    }
                });
            match copy {
                Some(Ok(true)) => {}
                Some(Ok(false)) | None => copied = false,
                Some(Err(_)) => {
                    self.sync_plane(index, Access::Read, false);
                    return Err(Error::StreamTorn { buffer });
                }
            }
            self.sync_plane(index, Access::Read, false);
            at += take;
            left -= take;
            to += take;
        }
        if copied {
            Ok(())
        } else {
            Err(Error::Stream(RingError::BadLength))
        }
    }

    /// Gives a frame's buffer back to the producer. The frame is gone either way: its marks are
    /// taken off when it is dropped, and a dma-buf is bracketed for the kernel first.
    pub fn release(&mut self, frame: HeldFrame) -> Result<(), Error> {
        let planes = self.planes.count();
        for plane in 0..planes {
            self.sync_plane(frame.buffer * planes + plane, Access::Read, false);
        }
        drop(frame);
        Ok(())
    }

    /// Posts a job for the producer. `false` means too many are waiting.
    pub fn post_job(&mut self, job: &[u8]) -> Result<bool, Error> {
        self.consumer.jobs().post(job).map_err(Error::Stream)
    }
}
