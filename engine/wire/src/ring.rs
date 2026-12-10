//! The shared memory of a frame stream, as the shm family lays it out (`docs/ring.md`). A stream is
//! four shm objects and two small pages, and this module says which is which and how each is sized:
//!
//! | Object | Shm type | Written by | Read by |
//! | --- | --- | --- | --- |
//! | frames | `shm_ring::Ring`: field 0 a frame's metadata as its payload, field 1 the frame-starts records ([`starts`]) | host | consumer |
//! | pool | `shm_ring_buffers::Pool`, the buffers, one descriptor per plane of each buffer | host (and consumer, for a stream it fills) | consumer |
//! | holds | a page of `shm_ring_holds::Marks`, one per consumer | consumer | host |
//! | doorbell | `shm_ring_doorbell::Doorbell`: an eventfd and a page | consumer (page), host (eventfd) | consumer |
//! | jobs | a second `shm_ring::Ring`, one field, a job's bytes as payload | consumer | host |
//! | job acks | one word: how many jobs the host has collected | host | consumer |
//!
//! The host makes every object and hands the consumer the descriptors in the order of [`fds`]. A
//! consumer that only has the shm crates and these descriptors can read the frames: see
//! `docs/streams.md#reading-with-the-shm-crates-alone`.
//!
//! A frame's buffers are named by pool index: buffer `b`'s plane `p` is pool buffer `b × planes + p`,
//! so a frame of several planes is an entry naming several pool buffers. Nothing here reads what a
//! frame or job carries: the contract says what the bytes mean.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use shm_ring::{
    FieldId, Flags, Mem, MemMut, ReadMap, RingError as ShmError, SampleTime, Spec, WriteMap,
};
use shm_ring_buffers::{BufferDesc, BufferIndex};

constants! {
/// The most buffers one stream has: what one pool and one set of holds can name.
pub const MAX_BUFFERS: u32 = shm_ring_buffers::MAX_BUFFERS;
/// The largest buffer.
pub const MAX_BUFFER_BYTES: u32 = 1 << 28;
/// The most buffer memory one stream maps.
pub const MAX_POOL_BYTES: u64 = 1 << 34;
/// The most jobs waiting at once.
pub const MAX_JOB_SLOTS: u32 = 64;
/// The largest job.
pub const MAX_JOB_BYTES: u32 = 4096;
/// Buffers start on multiples of this inside a shared pool.
pub const BUFFER_ALIGN: u64 = 4096;
/// The core-hash record of the pre-M34 core frame part: the first revision's frame metadata, 20
/// bytes (sequence, identity, length). It is folded into `CORE_HASH` with its value, so changing it
/// would refuse every peer at the handshake. Ring sizes do not come from it: the frame's metadata
/// is [`frame::META_BYTES`] (32, see [`FrameInfo`]), a shared-rings part change. Nothing computes an
/// offset or a size from this constant.
pub const FRAME_BYTES: usize = 20;
/// Pool buffers one frame may name: one per plane, at most `VIDEO_MAX_PLANES` (8).
pub const MAX_PLANES: usize = shm_ring_buffers::MAX_PER_FRAME;

/// The stream's end codes, stored in the frame ring's end word. Zero while the stream runs.
/// The host ends a stream the consumer may still be reading.
pub const STATE_OPEN: u32 = 0;
/// The stream ended because the host ended it: a stop, a close, or the host going away.
pub const STATE_CLOSED: u32 = 1;
/// The stream ended because the consumer broke the rules.
pub const STATE_FAULT: u32 = 2;
}

/// The stream ended because the device producing it failed. A new value in the existing end word,
/// not a new ring layout: a reader that does not know the code reads the stream as ended, kind
/// unknown.
///
/// Declared outside the `constants!` block above on purpose: that block's constants are folded into
/// the core hash, and a peer built before this code must still connect. It is an added value, which
/// the handshake does not check, as a field appended at the end is not.
pub const STATE_DEVICE_FAILED: u32 = 3;

/// The frame ring's metadata and its end words, folded into the shared-rings part. A frame whose
/// `reason` is 0 is a result; a nonzero `reason` says why the job ended with none ([`reason`]).
pub mod frame {
    constants! {
    /// Bytes of a frame's metadata: [`super::FrameInfo`] (sequence, identity, length, reason and end time).
    pub const META_BYTES: usize = 32;
    /// The buffer a job end names: none, since a job that ended with no result has no buffer.
    pub const NO_BUFFER: u32 = u32::MAX;
    }
}

/// Why a job ended without a result: a nonzero [`FrameInfo::reason`]. Each one is a word in the
/// reply ([`reason::word`]); a code this build does not know is passed through as its number.
pub mod reason {
    constants! {
    /// A frame that is a result.
    pub const NONE: u32 = 0;
    /// The block ran the job and flagged the result bad.
    pub const FAILED: u32 = 1;
    /// The job's time ran out, or the stream stopped with it still in flight.
    pub const TIMEOUT: u32 = 2;
    /// A job named a buffer of another stream that was not lent to it.
    pub const NOT_LENT: u32 = 3;
    /// A lent buffer's frame identity is not the job's identity.
    pub const IDENTITY_MISMATCH: u32 = 4;
    /// A lent buffer's size or stride does not fit the block's input.
    pub const SIZE_OR_STRIDE: u32 = 5;
    /// The block is wedged: a reset that did not recover it. Only a board restart frees it.
    pub const WEDGED: u32 = 6;
    /// The job names a buffer that is held or in use: by a consumer, or by a job in flight.
    pub const BUSY: u32 = 7;
    /// The job's configuration record is refused: a layout or field the block cannot run.
    pub const BAD_CONFIG: u32 = 8;
    }

    /// The reason as the one word a reply names it by. An unknown code is `"unknown"`.
    #[must_use]
    pub const fn word(code: u32) -> &'static str {
        match code {
            FAILED => "failed",
            TIMEOUT => "timeout",
            NOT_LENT => "not-lent",
            IDENTITY_MISMATCH => "identity-mismatch",
            SIZE_OR_STRIDE => "size-or-stride",
            WEDGED => "wedged",
            BUSY => "busy",
            BAD_CONFIG => "bad-config",
            _ => "unknown",
        }
    }
}

/// Where each descriptor of a stream is in the order the host passes them: the frame ring, the
/// pool page, the job ring, the job acks, the doorbell's eventfd, its page, the holds page, and then
/// the pool's buffers, one descriptor per plane of each buffer (shared memory is one descriptor).
/// The shm layouts this build reads: the ring's header and the marks page. A change to either is
/// a new layout value, and folding them into the shared-rings part's hash moves that hash, so a
/// peer whose layouts differ is told at the part, not by a misread stream.
pub mod layouts {
    constants! {
    pub const RING: u64 = shm_ring::LAYOUT;
    pub const MARKS: u64 = shm_ring_holds::LAYOUT;
    }
}

/// Folds the shared-rings part's constants into `hash`: the descriptor layout and the shm layouts.
#[cfg_attr(not(feature = "protocol"), allow(dead_code))]
const fn fold_shared(hash: u64) -> u64 {
    reason::fold_constants(frame::fold_constants(layouts::fold_constants(
        fds::fold_constants(hash),
    )))
}

pub mod fds {
    constants! {
    pub const RING: usize = 0;
    pub const POOL_PAGE: usize = 1;
    pub const JOB_RING: usize = 2;
    pub const JOB_ACKS: usize = 3;
    pub const BELL: usize = 4;
    pub const BELL_PAGE: usize = 5;
    pub const MARKS: usize = 6;
    /// The first buffer descriptor.
    pub const BUFFERS: usize = 7;
    /// How many descriptors come before the buffers'.
    pub const BEFORE: usize = BUFFERS;
    }
}

/// A shared structure whose layout value is not the one this build reads. Only the structures that
/// carry a layout value have one: the pool page, the doorbell and the entries are checked by their
/// magic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedLayout {
    /// The frame ring's header (`shm_ring::LAYOUT`, word 1).
    Ring,
    /// A reader's marks page (`shm_ring_holds::LAYOUT`, the top byte of word 0).
    Marks,
}

impl SharedLayout {
    /// The structure as a person reads it: the start of the message, "this ring is layout 1".
    #[must_use]
    pub const fn what(self) -> &'static str {
        match self {
            Self::Ring => "this ring",
            Self::Marks => "this marks page",
        }
    }

    /// The structure whose message `what` is: the shm crate's words for it, or `None`.
    fn named(what: &str) -> Option<Self> {
        [Self::Ring, Self::Marks]
            .into_iter()
            .find(|structure| structure.what() == what)
    }
}

/// A reader that is not the stream's consumer: a process the service hands a slot of a stream to
/// (`StreamTicket`). It reads the frame ring and the buffers read-only, and marks its buffers in
/// its own page only. See [`TicketReader`].
pub mod ticket {
    /// What a reader ticket may do, as bits of `rights` in StreamTicketRings. A reader may always read
    /// through its CPU mapping (enforced by the kernel). Importing a dma-buf (handing its descriptor
    /// to a device) lets the importer write the frame for every other reader: it is granted only
    /// where the policy says so.
    pub mod rights {
        constants! {
        /// The reader may map the buffers and read them.
        pub const READ: u8 = 1;
        /// The reader holds the buffers' descriptors and may import them into a device.
        pub const IMPORT: u8 = 2;
        }
    }

    /// The descriptors of a reader ticket, in the order the host passes them with
    /// `StreamTicketRings`. The ring and the pool are read-only; the marks, the bell and the
    /// liveness pipe are the reader's own.
    pub mod fds {
        constants! {
        /// The frame ring, read-only.
        pub const RING: usize = 0;
        /// The pool page, read-only.
        pub const POOL_PAGE: usize = 1;
        /// The reader's bell eventfd: the host rings it, the reader sleeps on it.
        pub const BELL: usize = 2;
        /// The reader's bell page: the reader's own.
        pub const BELL_PAGE: usize = 3;
        /// The reader's marks page: the reader's own. Its slot is the one the ticket gives.
        pub const MARKS: usize = 4;
        /// The write end of the reader's liveness pipe. The reader holds it, and nothing is
        /// written to it; when every copy of it is closed the host sees the reader is gone.
        pub const LIVENESS: usize = 5;
        /// The first buffer descriptor: the pool's buffers, one descriptor each for shared memory or each
        /// plane of each buffer for dma-bufs, read-only. There is one for a stream of shared memory.
        pub const BUFFERS: usize = 6;
        }
    }
}

/// What the shared-rings part folds into its hash: what [`fold_shared`] folds, then the descriptor
/// order of a reader ticket and the rights bits. The order is the layout the part stands for.
pub const fn fold_shared_rings(hash: u64) -> u64 {
    let hash = fold_shared(hash);
    let hash = ticket::fds::fold_constants(hash);
    ticket::rights::fold_constants(hash)
}

/// Why a [`TicketReader`] must stop, or a frame it read can't be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// The host cut this reader off. The value is its cut-off reason (`shm_ring_buffers::page::cut`):
    /// 1 held too many, 2 held too long, 3 stuck mid-change, 4 its liveness pipe hung up, 5 the
    /// service released it. A reader stops and asks for a new ticket.
    CutOff(u64),
    /// The buffer was reused while the frame was being read: its ticket changed. The bytes read
    /// from it can't be trusted, and nothing else from that frame is.
    Recycled,
    /// The stream ended: the ring's end code, [`STATE_CLOSED`] or [`STATE_FAULT`].
    Ended(u32),
    /// The stream's memory was replaced (a new consumer attached and got new memory). The ticket
    /// no longer refers to the stream's frames: ask for a new one.
    PoolChanged,
}

impl core::fmt::Display for Gone {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::CutOff(reason) => write!(f, "cut off by the host (reason {reason})"),
            Self::Recycled => f.write_str("the buffer was reused while the frame was read"),
            Self::Ended(state) => write!(f, "the stream ended (state {state})"),
            Self::PoolChanged => f.write_str("the stream's memory was replaced"),
        }
    }
}

/// What one frame gives a reader: its identity, its capture time and its bytes' length. The service
/// keys its own record of the frame by `identity`; nothing else pairs frames with records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TicketFrame {
    /// The buffer, as the stream numbers it (a plane's pool buffers are its buffer's).
    pub buffer: u32,
    /// The frame's length, across its planes.
    pub bytes: u32,
    pub sequence: u64,
    /// Means something only to the producer and the consumer.
    pub identity: u64,
    /// When the frame was captured, `CLOCK_MONOTONIC` nanoseconds: the ring entry's time, which is the
    /// frame's timestamp as the producer gives it.
    pub capture_ns: u64,
}

/// A reader of a stream's frames that holds a ticket: a slot the service was given by the host, with
/// the descriptors of [`ticket::fds`]. It reads the frame ring and the buffers read-only, and marks
/// buffers only through its own marks page. See the procedure in `docs/streams.md`.
pub struct TicketReader {
    layout: Layout,
    planes: u32,
    slot: u32,
    frames: shm_ring_buffers::BufferReader<ReadMap, shm_ring_holds::Marks<WriteMap>>,
    /// The frames this reader holds, by buffer: the frame's pool buffers with the ticket each was
    /// published with, and the hold of the frame's entry.
    held: Vec<Option<HeldFrame>>,
    bell: shm_ring_doorbell::Doorbell,
    /// Kept open so the host sees this reader go away when it does.
    _liveness: OwnedFd,
}

/// A frame a ticket reader holds: its hold, and each pool buffer's entry ticket.
struct HeldFrame {
    _held: shm_ring_buffers::Held<shm_ring_holds::Marks<WriteMap>>,
    tickets: [(u32, u32); shm_ring_buffers::MAX_PER_FRAME],
    count: usize,
}

impl core::fmt::Debug for TicketReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TicketReader")
            .field("slot", &self.slot)
            .field("layout", &self.layout)
            .field("planes", &self.planes)
            .finish_non_exhaustive()
    }
}

/// What [`TicketReader::pop`] found.
#[derive(Debug)]
pub enum Pop {
    /// A frame, held until it is released.
    Frame(TicketFrame),
    /// No frame is waiting.
    Empty,
    /// A frame came that this reader could not hold: it holds as many buffers as its ticket
    /// grants. The frame was skipped; release a held frame to read on.
    AtLimit,
}

impl TicketReader {
    /// Attaches from the descriptors of a ticket, in the order of [`ticket::fds`]: the six fixed ones,
    /// then the pool's descriptors. `planes` is each plane's length as the ticket gave it (empty for one
    /// plane of a whole buffer), and `shared` says the pool is one shared memfd. `slot` and `max_held` are
    /// the ones granted.
    ///
    /// # Errors
    ///
    /// [`RingError`] if the descriptors are the wrong number or can't be mapped as the layout says, or
    /// the ring isn't the one the layout describes.
    pub fn attach(
        descriptors: Vec<OwnedFd>,
        layout: Layout,
        planes: &[u32],
        shared: bool,
        slot: u32,
        max_held: u32,
    ) -> Result<Self, RingError> {
        let layout = layout.checked()?;
        let plane_count = planes.len().max(1) as u32;
        let descs = layout.pool_descs(shared, planes);
        let pool_fds = if shared { 1 } else { descs.len() };
        if descriptors.len() != ticket::fds::BUFFERS + pool_fds {
            return Err(RingError::BadLayout);
        }
        let mut descriptors = descriptors.into_iter();
        let mut next = || descriptors.next().ok_or(RingError::BadLayout);
        let ring = next()?;
        let pool_page = next()?;
        let bell_fd = next()?;
        let bell_page = next()?;
        let marks = next()?;
        let liveness = next()?;
        let buffer_fds: Vec<OwnedFd> = descriptors.collect();

        let reader = shm_ring::Reader::attach_from_start(ring)?;
        if reader.geometry().history() != layout.frame_slots {
            return Err(RingError::BadLayout);
        }
        let view = shm_ring_buffers::PoolView::attach(pool_page, buffer_fds, &descs)?;
        // Marks are per pool buffer, as the host lays them out.
        let marks = shm_ring_holds::Marks::over(
            WriteMap::new(marks)?,
            layout.buffers * plane_count,
            slot,
            max_held,
        )?;
        let frames = shm_ring_buffers::BufferReader::new(reader, FieldId(0), view, marks);
        let bell = shm_ring_doorbell::Doorbell::attach(bell_fd, bell_page)?;
        Ok(Self {
            held: (0..layout.buffers).map(|_| None).collect(),
            layout,
            planes: plane_count,
            slot,
            frames,
            bell,
            _liveness: liveness,
        })
    }

    /// The layout the ticket was granted with.
    #[must_use]
    pub const fn layout(&self) -> &Layout {
        &self.layout
    }

    /// The reader's slot: the number the host gave, which its marks are in.
    #[must_use]
    pub const fn slot(&self) -> u32 {
        self.slot
    }

    /// Takes the next frame and holds its buffers until [`release`](Self::release). [`Pop::Empty`]
    /// when no frame is waiting. [`Pop::AtLimit`] when a frame came that this reader could not hold
    /// because it holds as many buffers as its ticket grants: that frame is skipped, and the reader
    /// gives a held frame back before it reads on. Not an empty ring.
    ///
    /// # Errors
    ///
    /// [`Gone`] when the reader must stop: cut off, the stream ended, or its memory was replaced.
    pub fn pop(&mut self) -> Result<Pop, Gone> {
        let reason = self.frames.pool().cut_off_reason(self.slot);
        if reason != 0 {
            return Err(Gone::CutOff(reason));
        }
        let end = self.frames.end();
        if end != STATE_OPEN {
            return Err(Gone::Ended(end));
        }
        let planes = self.planes;
        let buffer_bytes = self.layout.buffer_bytes;
        match self.frames.next() {
            shm_ring_buffers::NextBatch::Frame(batch) => {
                let Some(info) = FrameInfo::decode(batch.meta) else {
                    return Ok(Pop::Empty);
                };
                let Some(first) = batch.held.buffer(0) else {
                    return Ok(Pop::Empty);
                };
                if info.bytes > buffer_bytes * planes {
                    return Ok(Pop::Empty);
                }
                let buffer = first.0 / planes;
                let mut tickets = [(0, 0); shm_ring_buffers::MAX_PER_FRAME];
                let mut count = 0;
                for index in 0..batch.held.len() {
                    if let (Some(pool), Some(ticket)) =
                        (batch.held.buffer(index), batch.held.ticket(index))
                    {
                        tickets[count] = (pool.0, ticket);
                        count += 1;
                    }
                }
                let frame = TicketFrame {
                    buffer,
                    bytes: info.bytes,
                    sequence: info.sequence,
                    identity: info.identity,
                    capture_ns: batch.time.as_nanos(),
                };
                if let Some(place) = self.held.get_mut(buffer as usize) {
                    *place = Some(HeldFrame {
                        _held: batch.held,
                        tickets,
                        count,
                    });
                }
                Ok(Pop::Frame(frame))
            }
            shm_ring_buffers::NextBatch::NoBuffers(_)
            | shm_ring_buffers::NextBatch::Empty
            | shm_ring_buffers::NextBatch::Skipped(_) => Ok(Pop::Empty),
            shm_ring_buffers::NextBatch::Limited => Ok(Pop::AtLimit),
            shm_ring_buffers::NextBatch::PoolChanged { .. } => Err(Gone::PoolChanged),
            shm_ring_buffers::NextBatch::CutOff => {
                let reason = self.frames.pool().cut_off_reason(self.slot);
                Err(Gone::CutOff(reason.max(1)))
            }
        }
    }

    /// Whether this reader holds frame buffer `buffer`.
    #[must_use]
    pub fn holds(&self, buffer: u32) -> bool {
        matches!(self.held.get(buffer as usize), Some(Some(_)))
    }

    /// Copies from plane `plane` of buffer `buffer` at `offset` into `out`, for a frame this reader
    /// holds. `false` if it doesn't hold the buffer or the range isn't in the plane. Call
    /// [`validate`](Self::validate) after the copy before using `out`.
    #[must_use]
    pub fn read_plane(&self, buffer: u32, plane: u32, offset: usize, out: &mut [u8]) -> bool {
        self.bytes_plane(buffer, plane)
            .and_then(|bytes| bytes.get(offset..offset.checked_add(out.len())?))
            .map(|src| out.copy_from_slice(src))
            .is_some()
    }

    /// Copies from the first plane (the whole buffer, for a stream of one plane) of `buffer`. See
    /// [`read_plane`](Self::read_plane).
    #[must_use]
    pub fn read(&self, buffer: u32, offset: usize, out: &mut [u8]) -> bool {
        self.read_plane(buffer, 0, offset, out)
    }

    /// The bytes of plane `plane` of buffer `buffer` in place, while this reader holds the frame. The same
    /// rule as [`read_plane`](Self::read_plane): [`validate`](Self::validate) before the bytes are used.
    #[must_use]
    pub fn bytes_plane(&self, buffer: u32, plane: u32) -> Option<&[u8]> {
        if !self.holds(buffer) || plane >= self.planes {
            return None;
        }
        self.frames
            .pool()
            .bytes(BufferIndex(buffer * self.planes + plane))
    }

    /// Step 3 of the procedure: after the bytes of frame buffer `buffer` were read, whether they are the
    /// frame's. Every pool buffer of the frame must still carry the ticket it was published with, and
    /// this reader must not have been cut off. Both are checked after the read, behind a fence, so a
    /// buffer reused during the read can't pass.
    ///
    /// # Errors
    ///
    /// [`Gone::Recycled`] if a ticket changed, or the buffer isn't held; [`Gone::CutOff`] if this reader
    /// was cut off.
    pub fn validate(&self, buffer: u32) -> Result<(), Gone> {
        // The cut-off reason first: a cut-off reader's buffers go back to the producer, which
        // reuses them, so a recycled buffer is the effect of a cut-off, and the reason is what
        // the reader needs to know.
        let reason = self.frames.pool().cut_off_reason(self.slot);
        if reason != 0 {
            return Err(Gone::CutOff(reason));
        }
        let Some(Some(frame)) = self.held.get(buffer as usize) else {
            return Err(Gone::Recycled);
        };
        for &(pool, ticket) in &frame.tickets[..frame.count] {
            if !self.frames.pool().still(BufferIndex(pool), ticket) {
                return Err(Gone::Recycled);
            }
        }
        Ok(())
    }

    /// Gives back frame buffer `buffer`, whose frame [`pop`](Self::pop) took. `false` if not held.
    pub fn release(&mut self, buffer: u32) -> bool {
        self.held
            .get_mut(buffer as usize)
            .and_then(Option::take)
            .is_some()
    }

    /// Sleeps until a frame may be ready, the stream ends, or `timeout` passes. As [`Consumer::wait`].
    ///
    /// # Errors
    ///
    /// If the poll on the doorbell fails.
    pub fn wait(&mut self, timeout: std::time::Duration) -> std::io::Result<bool> {
        let frames = &self.frames;
        let woke = self
            .bell
            .wait(Some(timeout), || frames.pending() > 0 || frames.end() != 0)?;
        Ok(!matches!(woke, shm_ring_doorbell::Wake::TimedOut))
    }

    /// Why the stream ended, as the ring's end word says: [`STATE_OPEN`] while it runs.
    #[must_use]
    pub fn state(&self) -> u32 {
        self.frames.end()
    }
}

/// The error for a ring that doesn't hold what the layout says, a job that doesn't fit, or a
/// shm operation that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RingError {
    /// The layout is outside the limits.
    BadLayout,
    /// A job is larger than the layout allows.
    JobTooLarge,
    /// The peer broke the rules: it skipped jobs it had no right to lose, or sent a frame or a
    /// buffer that can't be right.
    Broken,
    /// A buffer number outside the stream.
    BadBuffer,
    /// A length or range outside a buffer.
    BadLength,
    /// A shared structure's layout value is not the one this build reads. `which` names the
    /// structure, `found` is the value in the memory and `expected` the one this build implements.
    Layout {
        /// The structure whose layout is refused.
        which: SharedLayout,
        /// The value in the memory (0 for a structure never formatted).
        found: u64,
        /// The value this build reads.
        expected: u64,
    },
    /// The shared memory isn't the one the layout describes; the shm crate's message.
    Shm(String),
}

impl core::fmt::Display for RingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::BadLayout => f.write_str("the stream layout is out of range"),
            Self::JobTooLarge => f.write_str("a job too large for its destination"),
            Self::Broken => f.write_str("the stream's peer is malformed"),
            Self::BadBuffer => f.write_str("a buffer number outside the stream"),
            Self::BadLength => f.write_str("a length out of range"),
            Self::Layout {
                which,
                found,
                expected,
            } => write!(
                f,
                "{} is layout {found}; this build reads layout {expected}",
                which.what()
            ),
            Self::Shm(error) => write!(f, "shared memory: {error}"),
        }
    }
}

impl std::error::Error for RingError {}

impl From<std::io::Error> for RingError {
    fn from(error: std::io::Error) -> Self {
        Self::Shm(error.to_string())
    }
}

impl From<ShmError> for RingError {
    fn from(error: ShmError) -> Self {
        match error {
            // The shm crate's layout refusal, typed: which structure, and the two values.
            ShmError::Layout { what, found, reads } => match SharedLayout::named(what) {
                Some(which) => Self::Layout {
                    which,
                    found,
                    expected: reads,
                },
                None => Self::Shm(error.to_string()),
            },
            other => Self::Shm(other.to_string()),
        }
    }
}

/// What a stream's rings and buffers look like. Both sides hold their own copy: the host made it,
/// and the consumer was given it with the descriptors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub buffers: u32,
    pub buffer_bytes: u32,
    /// The frame ring's history: at least `buffers`, a power of two.
    pub frame_slots: u32,
    pub job_slots: u32,
    pub job_bytes: u32,
}

impl Layout {
    /// A layout with enough frame slots that a frame can only be lost when its reader stops.
    pub fn new(
        buffers: u32,
        buffer_bytes: u32,
        job_slots: u32,
        job_bytes: u32,
    ) -> Result<Self, RingError> {
        Self {
            buffers,
            buffer_bytes,
            frame_slots: buffers.checked_next_power_of_two().unwrap_or(0).max(2),
            job_slots: job_slots.checked_next_power_of_two().unwrap_or(0).max(2),
            job_bytes,
        }
        .checked()
    }

    /// Checks limits, for a layout that came from a peer or a file.
    pub fn checked(self) -> Result<Self, RingError> {
        let bad = self.buffers == 0
            || self.buffers > MAX_BUFFERS
            || self.buffer_bytes == 0
            || self.buffer_bytes > MAX_BUFFER_BYTES
            || !self.frame_slots.is_power_of_two()
            || self.frame_slots < self.buffers
            || self.frame_slots < 2
            || !self.job_slots.is_power_of_two()
            || self.job_slots < 2
            || self.job_slots > MAX_JOB_SLOTS
            || self.job_bytes == 0
            || self.job_bytes > MAX_JOB_BYTES
            || self.pool_bytes() > MAX_POOL_BYTES;
        if bad {
            Err(RingError::BadLayout)
        } else {
            Ok(self)
        }
    }

    /// Distance between buffers in a shared pool.
    #[must_use]
    pub const fn stride(&self) -> u64 {
        (self.buffer_bytes as u64).next_multiple_of(BUFFER_ALIGN)
    }

    /// Bytes a shared pool holds.
    #[must_use]
    pub const fn pool_bytes(&self) -> u64 {
        self.buffers as u64 * self.stride()
    }

    /// The shape of the frame ring: field 0, whose payloads are buffer entries naming up to
    /// [`MAX_PLANES`] pool buffers and carrying a frame's metadata, and field [`starts::FIELD`],
    /// the frame-starts records. A reader of field 0 alone passes the other field's samples over.
    #[must_use]
    pub const fn frame_spec(&self) -> Spec {
        Spec {
            fields: 2,
            history: self.frame_slots,
            max_payload: shm_ring_buffers::entry::len(MAX_PLANES, frame::META_BYTES) as u32,
            expiry_ms: 0,
        }
    }

    /// The shape of the job ring: one field, a job as its payload.
    #[must_use]
    pub const fn job_spec(&self) -> Spec {
        Spec {
            fields: 1,
            history: self.job_slots,
            max_payload: self.job_bytes,
            expiry_ms: 0,
        }
    }

    /// The pool buffers' descriptions, in pool order, for the consumer to attach with. `planes` is
    /// each plane's length, empty for one plane of a whole stride. A shared pool (`shared`) is one
    /// descriptor with every buffer at its stride; otherwise each plane of each buffer is its own
    /// descriptor, and pool buffer `b × planes + p` is buffer `b`'s plane `p` (see [`pool_index`]).
    #[must_use]
    pub fn pool_descs(&self, shared: bool, planes: &[u32]) -> Vec<BufferDesc> {
        let count = planes.len().max(1);
        let mut out = Vec::with_capacity(self.buffers as usize * count);
        for buffer in 0..self.buffers {
            for plane in 0..count {
                out.push(if shared {
                    BufferDesc {
                        descriptor: 0,
                        offset: u64::from(buffer) * self.stride(),
                        size: u64::from(self.buffer_bytes),
                    }
                } else {
                    BufferDesc {
                        descriptor: pool_index(buffer, plane as u32, count as u32) as u8,
                        offset: 0,
                        size: match planes.get(plane) {
                            Some(length) => u64::from(*length),
                            None => self.stride(),
                        },
                    }
                });
            }
        }
        out
    }
}

/// The index in the pool of plane `plane` of buffer `buffer`, for a stream of `planes` planes.
#[must_use]
pub const fn pool_index(buffer: u32, plane: u32, planes: u32) -> u32 {
    buffer * planes + plane
}

/// One frame a consumer took with [`Consumer::pop_entry`]: its buffer, and its metadata. The
/// buffer is held until [`Consumer::release`] gives it back. A frame always has a buffer; a job
/// that ended with none is an [`Entry::JobEnd`], never one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSlot {
    /// The buffer, as the producer numbers it (a plane's pool buffers are its buffer's).
    pub buffer: u32,
    /// The frame's length, across its planes.
    pub bytes: u32,
    pub sequence: u64,
    /// Means something only to the producer and the consumer.
    pub identity: u64,
    /// `CLOCK_MONOTONIC` nanoseconds of the frame's start.
    pub timestamp_ns: u64,
    /// `CLOCK_MONOTONIC` nanoseconds of the frame's end (EOF, or the block's finish); 0 when not stamped.
    pub end_ns: u64,
    /// Why the job ended with a result it flagged bad ([`reason`]); 0 for a result that is ok.
    pub reason: u32,
}

/// A job that ended without a result: its entry on the frame ring names no buffer. Its
/// [`reason`] is nonzero, and it has no bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobEnd {
    /// The producer's sequence for the entry, in order with the frames.
    pub sequence: u64,
    /// The job's identity.
    pub identity: u64,
    /// `CLOCK_MONOTONIC` nanoseconds when the entry was published.
    pub timestamp_ns: u64,
    /// `CLOCK_MONOTONIC` nanoseconds of the job's end; 0 when not stamped.
    pub end_ns: u64,
    /// Why the job ended without a result ([`reason`]). Never 0.
    pub reason: u32,
}

/// What [`Consumer::pop_entry`] took: a frame, or a job's end. Matching on it tells them apart, so
/// a job end can't be taken for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    /// A frame, its buffer held until released.
    Frame(FrameSlot),
    /// A job that ended without a result.
    JobEnd(JobEnd),
}

impl Entry {
    /// The frame, or `None` for a job end.
    #[must_use]
    pub const fn frame(self) -> Option<FrameSlot> {
        match self {
            Self::Frame(slot) => Some(slot),
            Self::JobEnd(_) => None,
        }
    }
}

/// One frame's metadata, as the frame ring's payload carries it, little-endian, 32 bytes:
///
/// | Bytes | Field |
/// | --- | --- |
/// | 0 to 7 | `sequence`: counts from the producer's start, one per frame |
/// | 8 to 15 | `identity`: means something only to the producer and the consumer |
/// | 16 to 19 | `bytes`: the frame's length across its planes; 0 for a job end |
/// | 20 to 23 | `reason`: 0 for a result, else why the job ended ([`reason`]) |
/// | 24 to 31 | `end_ns`: `CLOCK_MONOTONIC` nanoseconds of the end; 0 when the producer has none |
///
/// The frame's buffers are the entry's, not this. An entry with no buffer is a job end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameInfo {
    /// Counts from the producer's start, one per frame.
    pub sequence: u64,
    /// Means something only to the producer and the consumer.
    pub identity: u64,
    /// The frame's length, across its planes.
    pub bytes: u32,
    /// Why the job ended without a result; 0 for a frame that is one.
    pub reason: u32,
    /// The end of the frame, `CLOCK_MONOTONIC` nanoseconds; 0 when the producer has no time for it.
    pub end_ns: u64,
}

impl FrameInfo {
    #[must_use]
    pub fn encode(self) -> [u8; frame::META_BYTES] {
        let mut out = [0_u8; frame::META_BYTES];
        out[0..8].copy_from_slice(&self.sequence.to_le_bytes());
        out[8..16].copy_from_slice(&self.identity.to_le_bytes());
        out[16..20].copy_from_slice(&self.bytes.to_le_bytes());
        out[20..24].copy_from_slice(&self.reason.to_le_bytes());
        out[24..32].copy_from_slice(&self.end_ns.to_le_bytes());
        out
    }

    /// The metadata in `bytes`, or `None` if it is not exactly one frame's.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; frame::META_BYTES] = bytes.try_into().ok()?;
        Some(Self {
            sequence: u64::from_le_bytes(bytes[0..8].try_into().ok()?),
            identity: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            bytes: u32::from_le_bytes(bytes[16..20].try_into().ok()?),
            reason: u32::from_le_bytes(bytes[20..24].try_into().ok()?),
            end_ns: u64::from_le_bytes(bytes[24..32].try_into().ok()?),
        })
    }
}

/// The frame-starts part: a frame announced at its start, before it is published, on field
/// [`starts::FIELD`] of the frame ring. These constants are folded into that part's hash, and into
/// no other, so a peer from before them keeps every other part.
///
/// One record per sample, [`starts::RECORD_BYTES`] bytes, little-endian:
///
/// | Bytes | Field |
/// | --- | --- |
/// | 0 to 3 | `buffer`: the stream buffer the frame is written into (not a pool index) |
/// | 4 to 7 | `state`: [`starts::STARTED`] or [`starts::ABANDONED`]; another value is skipped |
/// | 8 to 15 | `sequence`: the sequence the frame is published with |
/// | 16 to 23 | `start_ns`: `CLOCK_MONOTONIC` nanoseconds of the frame's start |
///
/// The sample's time is `start_ns` too. A started record comes before the frame entry with the
/// same buffer and sequence; an abandoned one says that start's frame will never be published.
pub mod starts {
    constants! {
    /// The frame ring's field the records are on. Field 0 is the frames'.
    pub const FIELD: u16 = 1;
    /// Bytes of one record.
    pub const RECORD_BYTES: usize = 24;
    /// The frame began, into `buffer`.
    pub const STARTED: u32 = 1;
    /// The frame that began will not be published.
    pub const ABANDONED: u32 = 2;
    }
}

/// One record of the frame-starts field ([`starts`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartRecord {
    /// The stream buffer the frame is written into.
    pub buffer: u32,
    /// [`starts::STARTED`] or [`starts::ABANDONED`].
    pub state: u32,
    /// The sequence the frame is published with.
    pub sequence: u64,
    /// The frame's start, `CLOCK_MONOTONIC` nanoseconds.
    pub start_ns: u64,
}

impl StartRecord {
    #[must_use]
    pub fn encode(self) -> [u8; starts::RECORD_BYTES] {
        let mut out = [0_u8; starts::RECORD_BYTES];
        out[0..4].copy_from_slice(&self.buffer.to_le_bytes());
        out[4..8].copy_from_slice(&self.state.to_le_bytes());
        out[8..16].copy_from_slice(&self.sequence.to_le_bytes());
        out[16..24].copy_from_slice(&self.start_ns.to_le_bytes());
        out
    }

    /// The record in `bytes`, or `None` if it is not exactly one.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; starts::RECORD_BYTES] = bytes.try_into().ok()?;
        Some(Self {
            buffer: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            state: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            sequence: u64::from_le_bytes(bytes[8..16].try_into().ok()?),
            start_ns: u64::from_le_bytes(bytes[16..24].try_into().ok()?),
        })
    }
}

/// What the frame-starts part folds into its hash: the field, the record and its states.
#[cfg_attr(not(feature = "protocol"), allow(dead_code))]
pub(crate) const fn fold_frame_starts(hash: u64) -> u64 {
    starts::fold_constants(hash)
}

/// Reads the frame-starts field of a frame ring, by its own lane: a second reader of the same
/// memory, so the frame reader's order is untouched. Allocates nothing once made.
pub struct StartReader {
    reader: shm_ring::Reader<ReadMap>,
    /// The lane sequence of the next record to read.
    next: u64,
    /// Records the ring wrote over before they were read.
    missed: u64,
}

impl StartReader {
    /// A reader over the ring `ring` names, from its first record. `None` when the ring has no
    /// frame-starts field (a host from before it).
    ///
    /// # Errors
    ///
    /// [`RingError`] if the ring can't be mapped.
    pub fn attach(ring: OwnedFd) -> Result<Option<Self>, RingError> {
        let reader = shm_ring::Reader::attach_from_start(ring)?;
        if reader.geometry().fields() <= u32::from(starts::FIELD) {
            return Ok(None);
        }
        Ok(Some(Self {
            reader,
            next: 0,
            missed: 0,
        }))
    }

    /// The next record, or `None` when none is waiting. Records the ring wrote over before this
    /// reader got to them are passed over and counted in [`missed`](Self::missed); a record that
    /// is not one (wrong length) is passed over too.
    pub fn next_record(&mut self) -> Option<StartRecord> {
        let field = FieldId(starts::FIELD);
        let head = self.reader.lane_head(field);
        let history = u64::from(self.reader.geometry().history());
        while self.next < head {
            if head - self.next > history {
                let oldest = head - history;
                self.missed += oldest - self.next;
                self.next = oldest;
            }
            let at = self.next;
            self.next += 1;
            match self.reader.at(field, at) {
                Some(sample) => {
                    if let Some(record) = StartRecord::decode(sample.payload) {
                        return Some(record);
                    }
                }
                None => self.missed += 1,
            }
        }
        None
    }

    /// Whether a record is waiting: the frame-starts lane has one this reader has not looked at.
    /// Reads only the lane's head, so a wait can ask it after arming the doorbell.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.reader.lane_head(FieldId(starts::FIELD)) > self.next
    }

    /// Records the ring wrote over before this reader read them.
    #[must_use]
    pub const fn missed(&self) -> u64 {
        self.missed
    }
}

impl core::fmt::Debug for StartReader {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StartReader")
            .field("next", &self.next)
            .field("missed", &self.missed)
            .finish_non_exhaustive()
    }
}

/// The job-ack page, written by the host: word 0 is how many jobs it has collected, and words 1 to 5
/// say the state of the stream's producer ([`producer`]). A reader that knows only word 0 ignores
/// the rest. The page's size is not in any hash: it is not a layout the handshake checks.
pub const JOB_ACK_BYTES: usize = 64;

/// The producer's state, as words 1 to 5 of the job-ack page. The host writes them under a
/// sequence lock (word 1 is odd while it writes), so a reader never sees half an edge.
pub mod producer {
    /// Word of the sequence lock.
    pub const SEQ: usize = 1;
    /// Word counting the producer's state changes on this page.
    pub const EDGES: usize = 2;
    /// Word of the state: [`RUNNING`], [`RETRYING`] or [`HELD`]; any other value is passed through.
    pub const STATE: usize = 3;
    /// Word of `CLOCK_MONOTONIC` nanoseconds of the stall's start, 0 while running.
    pub const SINCE: usize = 4;
    /// Word of the last change back to running: [`KEPT`] or [`LOST`].
    pub const RECOVERY: usize = 5;
    /// Words a page needs to carry the state.
    pub const WORDS: usize = 6;
    /// The device is working.
    pub const RUNNING: u64 = 0;
    /// The device failed and the host is retrying it.
    pub const RETRYING: u64 = 1;
    /// The device has stopped because a consumer holds what it needs (every buffer of a stream):
    /// the stall is the consumer's to end, by giving back what it holds.
    pub const HELD: u64 = 2;
    /// The same driver instance recovered: what the caller gave it is still there.
    pub const KEPT: u64 = 0;
    /// The host bound the device again, as a new driver instance: what the caller gave it is gone.
    pub const LOST: u64 = 1;
}

/// The producer's state as the job-ack page says it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProducerWords {
    pub edges: u64,
    pub state: u64,
    pub since_ns: u64,
    pub recovery: u64,
}

/// The consumer's end of the job ring: posts a job, or says the ring is full. Never waits.
pub struct JobPoster {
    ring: shm_ring::Writer<WriteMap>,
    acks: ReadMap,
    job_bytes: u32,
    slots: u32,
    /// The job doorbell, when the host gave one (the job-bell part): rung after a post while the
    /// host's page says the producer sleeps.
    bell: Option<shm_ring_doorbell::Bell>,
}

impl core::fmt::Debug for JobPoster {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("JobPoster")
            .field("slots", &self.slots)
            .field("job_bytes", &self.job_bytes)
            .finish_non_exhaustive()
    }
}

impl JobPoster {
    /// Takes the write end of the job ring and the job-ack page, read-only.
    pub fn new(ring: OwnedFd, acks: OwnedFd, layout: &Layout) -> Result<Self, RingError> {
        let ring = shm_ring::Writer::attach(ring)?;
        let acks = ReadMap::new(acks)?;
        if ring.geometry().history() != layout.job_slots || acks.words() < 1 {
            return Err(RingError::BadLayout);
        }
        Ok(Self {
            ring,
            acks,
            job_bytes: layout.job_bytes,
            slots: layout.job_slots,
            bell: None,
        })
    }

    /// Rings `bell` after each post the producer may be asleep for: the job doorbell the host
    /// passed at the end of a StreamOpenBell's answer (its eventfd and page, read-only).
    pub fn set_bell(&mut self, bell: shm_ring_doorbell::Bell) {
        self.bell = Some(bell);
    }

    /// Whether posts ring the host: the host gave this poster a job doorbell.
    #[must_use]
    pub fn rings(&self) -> bool {
        self.bell.is_some()
    }

    /// The producer's state, read as one consistent set; `None` from a host whose page has no room
    /// for it (it is then not saying anything, which reads as running).
    #[must_use]
    pub fn producer(&self) -> Option<ProducerWords> {
        use std::sync::atomic::{Ordering, fence};
        if self.acks.words() < producer::WORDS {
            return None;
        }
        loop {
            let first = self.acks.load(producer::SEQ, Ordering::Acquire);
            if first & 1 == 1 {
                std::hint::spin_loop();
                continue;
            }
            let words = ProducerWords {
                edges: self.acks.load(producer::EDGES, Ordering::Relaxed),
                state: self.acks.load(producer::STATE, Ordering::Relaxed),
                since_ns: self.acks.load(producer::SINCE, Ordering::Relaxed),
                recovery: self.acks.load(producer::RECOVERY, Ordering::Relaxed),
            };
            fence(Ordering::Acquire);
            if self.acks.load(producer::SEQ, Ordering::Relaxed) == first {
                return Some(words);
            }
        }
    }

    /// Posts `job`. `false`, and nothing posted, when `job_slots` jobs are waiting, because the
    /// host has not collected them yet. A job longer than the layout allows is an error.
    pub fn post(&mut self, job: &[u8]) -> Result<bool, RingError> {
        if job.len() > self.job_bytes as usize {
            return Err(RingError::JobTooLarge);
        }
        let collected = self.acks.load(0, std::sync::atomic::Ordering::Acquire);
        let waiting = self.ring.published().saturating_sub(collected);
        if waiting >= u64::from(self.slots) {
            return Ok(false);
        }
        self.ring
            .publish(FieldId(0), SampleTime::ZERO, Flags::NONE, job)
            .map_err(|_| RingError::BadLayout)?;
        // The lost-wakeup rule, the consumer's half (see `JobCollector::next` for the host's): the
        // publish above stored the job ring's head (Release); `Bell::ring` then fences (SeqCst) and
        // reads the host's page word 0 (Acquire), and writes the eventfd only if the host is
        // asleep and was not rung for this sleep already. One ring per sleep, however many posts.
        if let Some(bell) = self.bell.as_mut() {
            bell.ring();
        }
        Ok(true)
    }
}

/// The host's end of the job ring: takes each job in order and tells the consumer how many it
/// has collected.
pub struct JobCollector {
    reader: shm_ring::Reader<ReadMap>,
    acks: WriteMap,
    collected: u64,
    /// The producer words' sequence lock, as this end last wrote it.
    seq: u64,
    job_bytes: u32,
    /// The job doorbell, the host's side, when the consumer asked for one; and whether its page
    /// says "asleep" now.
    bell: Option<(shm_ring_doorbell::Doorbell, bool)>,
}

impl core::fmt::Debug for JobCollector {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("JobCollector")
            .field("collected", &self.collected)
            .finish_non_exhaustive()
    }
}

impl JobCollector {
    /// Takes the read end of the job ring and the job-ack page, writable.
    pub fn new(ring: OwnedFd, acks: OwnedFd, layout: &Layout) -> Result<Self, RingError> {
        let reader = shm_ring::Reader::attach(ring)?;
        let acks = WriteMap::new(acks)?;
        if reader.geometry().history() != layout.job_slots || acks.words() < 1 {
            return Err(RingError::BadLayout);
        }
        Ok(Self {
            reader,
            acks,
            collected: 0,
            seq: 0,
            job_bytes: layout.job_bytes,
            bell: None,
        })
    }

    /// Sleeps on `bell` whenever the ring is found empty (see [`next`](Self::next)): the job
    /// doorbell whose publisher's side the consumer was given.
    pub fn set_bell(&mut self, bell: shm_ring_doorbell::Doorbell) {
        self.bell = Some((bell, false));
    }

    /// Stops sleeping on the job doorbell: the ring is read as it was before [`set_bell`](Self::set_bell).
    pub fn clear_bell(&mut self) {
        self.bell = None;
    }

    /// Whether the consumer rings when it posts: this end has a job doorbell.
    #[must_use]
    pub fn rings(&self) -> bool {
        self.bell.is_some()
    }

    /// Writes the producer's state into the page, under the sequence lock. A page with no room for
    /// it is left as it is.
    pub fn set_producer(&mut self, words: ProducerWords) {
        use std::sync::atomic::{Ordering, fence};
        if self.acks.words() < producer::WORDS {
            return;
        }
        self.seq += 2;
        self.acks
            .store(producer::SEQ, self.seq - 1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.acks
            .store(producer::EDGES, words.edges, Ordering::Relaxed);
        self.acks
            .store(producer::STATE, words.state, Ordering::Relaxed);
        self.acks
            .store(producer::SINCE, words.since_ns, Ordering::Relaxed);
        self.acks
            .store(producer::RECOVERY, words.recovery, Ordering::Relaxed);
        self.acks.store(producer::SEQ, self.seq, Ordering::Release);
    }

    /// The next job in `out`, its length; `None` if there is none. A job the reader lost (the
    /// consumer posted more than the ring holds) is [`RingError::Broken`]: the consumer broke the
    /// rules, and nothing it posted after the lost job can be trusted in order.
    ///
    /// With a job doorbell, an empty ring puts the producer to sleep on it. The lost-wakeup rule,
    /// the host's half: `Doorbell::arm` stores "asleep" in the page's word 0 (SeqCst) and fences
    /// (SeqCst), and then the ring's head is read once more. The consumer's half stores the head,
    /// fences, and reads word 0 ([`JobPoster::post`]). The two fences are in one total order: if
    /// this one is first the consumer sees "asleep" and rings, and if the consumer's is first this
    /// look finds its job. A job found while asleep marks the page awake.
    ///
    /// Every empty look arms a new sleep, even when the page already says asleep. The consumer
    /// rings once per sleep, and the watcher takes the ring out of the eventfd before this end
    /// looks: a ring may already be spent, by a post whose job an earlier look took, and a look
    /// that then finds nothing must not stay in that sleep, or the next post (which sees it rung)
    /// rings no one. The `job_model` loom test found that interleaving.
    pub fn next(&mut self, out: &mut [u8]) -> Result<Option<usize>, RingError> {
        let mut next = self.reader.next();
        if let Some((bell, asleep)) = self.bell.as_mut() {
            if matches!(next, shm_ring::Next::Empty) {
                bell.arm();
                *asleep = true;
                next = self.reader.next();
            }
            if *asleep && !matches!(next, shm_ring::Next::Empty) {
                bell.awake();
                *asleep = false;
            }
        }
        match next {
            shm_ring::Next::Empty => Ok(None),
            shm_ring::Next::Skipped(_) => Err(RingError::Broken),
            shm_ring::Next::Sample(sample) => {
                let len = sample.payload.len();
                if len > self.job_bytes as usize || len > out.len() {
                    return Err(RingError::JobTooLarge);
                }
                out[..len].copy_from_slice(sample.payload);
                self.collected += 1;
                use std::sync::atomic::Ordering;
                self.acks.store(0, self.collected, Ordering::Release);
                Ok(Some(len))
            }
        }
    }
}

/// The consumer's end of a stream, assembled from the descriptors the host passed in the order of
/// [`fds`]. Every mapping is checked by the shm crates when it is made; nothing here reads a value
/// from the shared memory that the layout doesn't already give.
///
/// A consumer reads frames with [`frames`](Self::frames), returns buffers by dropping their held
/// frames, posts jobs with [`jobs`](Self::jobs), and waits with [`doorbell`](Self::doorbell).
pub struct Consumer {
    layout: Layout,
    /// The pool page as the host passed it (read-only), kept so it can be handed on to another
    /// reader. The pool's own view has a mapping of it, not the descriptor.
    pool_page: OwnedFd,
    /// Whether the buffers' memory is mapped here. An unmapped consumer's pool view maps stand-in
    /// memory of the same shape instead (see [`Mapping::Unmapped`]), so its bytes are never read.
    mapped: bool,
    /// The buffers' descriptors, as the host passed them, kept by an unmapped consumer so that it
    /// can hand them on. A mapped consumer's view owns them, and this is empty.
    pool_fds: Vec<OwnedFd>,
    frames: shm_ring_buffers::BufferReader<ReadMap, shm_ring_holds::Marks<WriteMap>>,
    /// The frame-starts field's reader; `None` on a ring without that field.
    starts: Option<StartReader>,
    /// The frames [`pop_entry`](Self::pop_entry) took and nobody has released, by buffer.
    held: Vec<Option<shm_ring_buffers::Held<shm_ring_holds::Marks<WriteMap>>>>,
    /// How many planes each buffer has: one, or each plane's pool buffer.
    planes: u32,
    /// The buffers a consumer that fills them maps writable, apart from the reader's own view.
    fills: Option<shm_ring_buffers::PoolView>,
    jobs: JobPoster,
    bell: shm_ring_doorbell::Doorbell,
    /// The producer's state changes this consumer's [`wait`](Self::wait) has already woken for.
    seen_edges: u64,
}

impl core::fmt::Debug for Consumer {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Consumer")
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

/// How a consumer maps a stream's buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    /// Read-only: frames are read in place.
    ReadOnly,
    /// Writable as well, for a stream the consumer fills.
    Writable,
    /// Not at all. The buffers' memory is never mapped by this consumer: its descriptors are kept
    /// and handed on as they are. The rings, the holds, the pool page and the doorbell are mapped
    /// as the protocol needs them. The pool view the frame reader holds maps stand-in memory of
    /// the same shape, a sealed memfd as large as each descriptor's buffers, which nothing writes
    /// or reads; [`Consumer::read`] and [`Consumer::mapped`] keep it from being read.
    Unmapped,
}

impl Consumer {
    /// Attaches to a stream from its descriptors, in the order of [`fds`] followed by the pool's
    /// buffers. `planes` are each plane's length (empty for one plane of a whole stride), and
    /// `shared` says the pool is one descriptor. `writable` maps the buffers writable too, for a
    /// stream the consumer fills.
    ///
    /// # Errors
    ///
    /// [`RingError`] if the descriptors are the wrong number or can't be mapped as the layout
    /// says, or the rings aren't the ones the layout describes.
    pub fn attach(
        descriptors: Vec<OwnedFd>,
        layout: Layout,
        planes: &[u32],
        shared: bool,
        writable: bool,
    ) -> Result<Self, RingError> {
        let mapping = if writable {
            Mapping::Writable
        } else {
            Mapping::ReadOnly
        };
        Self::attach_with(descriptors, layout, planes, shared, mapping)
    }

    /// As [`attach`](Self::attach), with how the buffers are mapped: see [`Mapping`].
    ///
    /// # Errors
    ///
    /// As [`attach`](Self::attach).
    pub fn attach_with(
        descriptors: Vec<OwnedFd>,
        layout: Layout,
        planes: &[u32],
        shared: bool,
        mapping: Mapping,
    ) -> Result<Self, RingError> {
        Self::attach_held(descriptors, layout, planes, shared, mapping, 0)
    }

    /// As [`attach_with`](Self::attach_with), and the consumer holds at most `max_held` buffers at
    /// once: a frame that would be its `max_held + 1`th is not taken, and the read says so
    /// (`Pop::AtLimit` here, `Next::AtLimit` in the client). Zero is no limit. This is the
    /// consumer's declared hold: the host reserves that many buffers for it, so it is the bound the
    /// readers' grants were made against.
    ///
    /// # Errors
    ///
    /// As [`attach`](Self::attach).
    pub fn attach_held(
        descriptors: Vec<OwnedFd>,
        layout: Layout,
        planes: &[u32],
        shared: bool,
        mapping: Mapping,
        max_held: u32,
    ) -> Result<Self, RingError> {
        let layout = layout.checked()?;
        let descs = layout.pool_descs(shared, planes);
        let pool_fds = if shared { 1 } else { descs.len() };
        if descriptors.len() != fds::BUFFERS + pool_fds {
            return Err(RingError::BadLayout);
        }
        let mut descriptors = descriptors.into_iter();
        let mut next = || descriptors.next().ok_or(RingError::BadLayout);
        let ring = next()?;
        let pool_page = next()?;
        let job_ring = next()?;
        let job_acks = next()?;
        let bell_fd = next()?;
        let bell_page = next()?;
        let marks = next()?;
        let buffer_fds: Vec<OwnedFd> = descriptors.collect();

        // The ring is new for this attachment, so the consumer reads from its first sample: a
        // frame the host published on standby before this consumer could map the ring is still
        // there.
        let starts = StartReader::attach(clone_owned(&ring)?)?;
        let reader = shm_ring::Reader::attach_from_start(ring)?;
        if reader.geometry().history() != layout.frame_slots {
            return Err(RingError::BadLayout);
        }
        let kept = clone_owned(&pool_page)?;
        let (fills, view, kept_fds) = match mapping {
            Mapping::Writable => {
                let fills = shm_ring_buffers::PoolView::attach_writable(
                    clone_owned(&pool_page)?,
                    clone_all(&buffer_fds)?,
                    &descs,
                )?;
                let view =
                    shm_ring_buffers::PoolView::attach_writable(pool_page, buffer_fds, &descs)?;
                (Some(fills), view, Vec::new())
            }
            Mapping::ReadOnly => (
                None,
                shm_ring_buffers::PoolView::attach(pool_page, buffer_fds, &descs)?,
                Vec::new(),
            ),
            Mapping::Unmapped => {
                // The view needs descriptors it can map, and each must be as large as the buffers
                // reach into it. One sealed memfd of the largest reach serves for every one.
                let reach = descs
                    .iter()
                    .map(|desc| desc.offset.checked_add(desc.size))
                    .try_fold(0_u64, |most, end| end.map(|end| most.max(end)))
                    .and_then(|most| usize::try_from(most).ok())
                    .ok_or(RingError::BadLayout)?;
                let stand_in = shm_ring::sealed_memfd(reach)?;
                let stand_ins = (0..pool_fds)
                    .map(|_| clone_owned(&stand_in))
                    .collect::<Result<Vec<_>, _>>()?;
                let view = shm_ring_buffers::PoolView::attach(pool_page, stand_ins, &descs)?;
                (None, view, buffer_fds)
            }
        };
        let mapped = mapping != Mapping::Unmapped;
        let marks = shm_ring_holds::Marks::over(
            WriteMap::new(marks)?,
            layout.buffers * planes.len().max(1) as u32,
            0,
            max_held,
        )?;
        let frames = shm_ring_buffers::BufferReader::new(reader, FieldId(0), view, marks);
        let jobs = JobPoster::new(job_ring, job_acks, &layout)?;
        let bell = shm_ring_doorbell::Doorbell::attach(bell_fd, bell_page)?;
        Ok(Self {
            pool_page: kept,
            mapped,
            pool_fds: kept_fds,
            held: (0..layout.buffers).map(|_| None).collect(),
            planes: planes.len().max(1) as u32,
            layout,
            frames,
            starts,
            fills,
            jobs,
            bell,
            seen_edges: 0,
        })
    }

    /// The layout the stream was attached with.
    #[must_use]
    pub const fn layout(&self) -> &Layout {
        &self.layout
    }

    /// Takes the next entry: a frame, held until [`release`](Self::release) gives its buffer back,
    /// or a job's end. `Ok(None)` when nothing is waiting. Frames the ring lost before the consumer
    /// got to them are skipped, as [`shm_ring_buffers::BufferReader::next`] does.
    ///
    /// # Errors
    ///
    /// [`RingError::Broken`] if the entry's metadata or buffers can't be right, or the topic
    /// ended.
    pub fn pop_entry(&mut self) -> Result<Option<Entry>, RingError> {
        let planes = self.planes;
        let buffer_bytes = self.layout.buffer_bytes;
        let taken = match self.frames.next() {
            shm_ring_buffers::NextBatch::Frame(batch) => {
                let info = FrameInfo::decode(batch.meta).ok_or(RingError::Broken)?;
                let first = batch.held.buffer(0).ok_or(RingError::Broken)?;
                let buffer = first.0 / planes;
                if info.bytes > buffer_bytes * planes {
                    return Err(RingError::Broken);
                }
                let slot = FrameSlot {
                    buffer,
                    bytes: info.bytes,
                    sequence: info.sequence,
                    identity: info.identity,
                    timestamp_ns: batch.time.as_nanos(),
                    end_ns: info.end_ns,
                    reason: info.reason,
                };
                let held = batch.held;
                if let Some(place) = self.held.get_mut(buffer as usize) {
                    *place = Some(held);
                }
                Some(Entry::Frame(slot))
            }
            shm_ring_buffers::NextBatch::NoBuffers(entry) => {
                // A job's end: no buffer, and no result to hold. Only a nonzero reason says so.
                let info = FrameInfo::decode(entry.meta).ok_or(RingError::Broken)?;
                if info.reason == reason::NONE || info.bytes != 0 {
                    return Err(RingError::Broken);
                }
                Some(Entry::JobEnd(JobEnd {
                    sequence: info.sequence,
                    identity: info.identity,
                    timestamp_ns: entry.time.as_nanos(),
                    end_ns: info.end_ns,
                    reason: info.reason,
                }))
            }
            shm_ring_buffers::NextBatch::Empty
            | shm_ring_buffers::NextBatch::Skipped(_)
            | shm_ring_buffers::NextBatch::Limited => None,
            shm_ring_buffers::NextBatch::PoolChanged { .. }
            | shm_ring_buffers::NextBatch::CutOff => return Err(RingError::Broken),
        };
        Ok(taken)
    }

    /// Copies `data` into whole buffer `buffer` at `offset`, on a stream attached writable, for a
    /// buffer the consumer fills. `false` if the stream isn't writable, or the range isn't in the
    /// buffer. A stream of one plane per buffer; see [`crate::ring`] for planes.
    pub fn write(&mut self, buffer: u32, offset: usize, data: &[u8]) -> bool {
        let Some(fills) = self.fills.as_mut() else {
            return false;
        };
        fills
            .bytes_mut(BufferIndex(buffer))
            .and_then(|bytes| bytes.get_mut(offset..offset.checked_add(data.len())?))
            .map(|dst| dst.copy_from_slice(data))
            .is_some()
    }

    /// Whether this consumer maps the buffers' memory. An unmapped one ([`Mapping::Unmapped`])
    /// reads and writes nothing through [`read`](Self::read) and [`write`](Self::write), and its
    /// frames' bytes are not its to read.
    #[must_use]
    pub const fn mapped(&self) -> bool {
        self.mapped
    }

    /// The descriptor of the pool's buffer `buffer`, and where the buffer is in it. For an
    /// unmapped consumer this is the descriptor the host passed, not the stand-in its view maps.
    #[must_use]
    pub fn descriptor(&self, buffer: BufferIndex) -> Option<(BorrowedFd<'_>, BufferDesc)> {
        if self.mapped {
            return self.frames.pool().descriptor(buffer);
        }
        let (_, desc) = self.frames.pool().descriptor(buffer)?;
        Some((
            self.pool_fds.get(usize::from(desc.descriptor))?.as_fd(),
            desc,
        ))
    }

    /// Copies from whole buffer `buffer` at `offset` into `out`, for a buffer that isn't a frame.
    /// `false` if the range isn't in the buffer, this consumer doesn't map the buffers, or the
    /// buffer was reused while it was copied (`out` is then not the buffer's: it is not to be
    /// used). A stream of one plane per buffer.
    #[must_use]
    pub fn read(&self, buffer: u32, offset: usize, out: &mut [u8]) -> bool {
        if !self.mapped {
            return false;
        }
        let Some(end) = offset.checked_add(out.len()) else {
            return false;
        };
        matches!(
            self.frames
                .pool()
                .read(BufferIndex(buffer), |bytes| match bytes.get(offset..end) {
                    Some(src) => {
                        out.copy_from_slice(src);
                        true
                    }
                    None => false,
                }),
            Some(Ok(true))
        )
    }

    /// Gives back a buffer whose frame [`pop_entry`](Self::pop_entry) took. `false` if this
    /// consumer doesn't hold it.
    pub fn release(&mut self, buffer: u32) -> bool {
        self.held
            .get_mut(buffer as usize)
            .and_then(Option::take)
            .is_some()
    }

    /// The buffer reader of the frame ring. Its held frames give their buffers back when dropped.
    #[must_use]
    pub const fn frames(
        &self,
    ) -> &shm_ring_buffers::BufferReader<ReadMap, shm_ring_holds::Marks<WriteMap>> {
        &self.frames
    }

    /// Whether the frame ring has the frame-starts field.
    #[must_use]
    pub const fn has_starts(&self) -> bool {
        self.starts.is_some()
    }

    /// The frame-starts field's reader, to look at without reading. `None` as for
    /// [`starts_mut`](Self::starts_mut).
    #[must_use]
    pub const fn starts(&self) -> Option<&StartReader> {
        self.starts.as_ref()
    }

    /// The frame-starts field's reader, or `None` on a ring without that field (a host from before
    /// the frame-starts part). See [`starts`].
    pub fn starts_mut(&mut self) -> Option<&mut StartReader> {
        self.starts.as_mut()
    }

    /// The buffer reader of the frame ring, to read frames from.
    pub fn frames_mut(
        &mut self,
    ) -> &mut shm_ring_buffers::BufferReader<ReadMap, shm_ring_holds::Marks<WriteMap>> {
        &mut self.frames
    }

    /// The pool page descriptor, read-only, as the host passed it: a second reader attaches with it
    /// and the pool's descriptors (see `PoolView::attach`).
    #[must_use]
    pub const fn pool_page(&self) -> &OwnedFd {
        &self.pool_page
    }

    /// The writable view of the pool, for a stream the consumer fills; `None` otherwise.
    pub fn fills(&mut self) -> Option<&mut shm_ring_buffers::PoolView> {
        self.fills.as_mut()
    }

    /// Sleeps until a frame may be ready, the stream ends, the producer's state changes, or `timeout` passes. `Ok(false)` only
    /// for the timeout: a frame may still be there after `true`, and a caller reads again.
    ///
    /// # Errors
    ///
    /// If the poll on the doorbell fails.
    pub fn wait(&mut self, timeout: std::time::Duration) -> std::io::Result<bool> {
        let frames = &self.frames;
        let jobs = &self.jobs;
        let seen = self.seen_edges;
        let changed = || jobs.producer().is_some_and(|words| words.edges != seen);
        let woke = self.bell.wait(Some(timeout), || {
            frames.pending() > 0 || frames.end() != 0 || changed()
        })?;
        // The change that woke it is looked at once: the next wait sleeps again.
        if let Some(words) = self.jobs.producer() {
            self.seen_edges = words.edges;
        }
        Ok(!matches!(woke, shm_ring_doorbell::Wake::TimedOut))
    }

    /// The producer's state words (see [`producer`]); `None` when the host's page has none.
    #[must_use]
    pub fn producer(&self) -> Option<ProducerWords> {
        self.jobs.producer()
    }

    /// Posts jobs. See [`JobPoster::post`].
    pub fn jobs(&mut self) -> &mut JobPoster {
        &mut self.jobs
    }

    /// Whether this consumer's job posts ring the host (see [`JobPoster::rings`]).
    #[must_use]
    pub fn jobs_ring(&self) -> bool {
        self.jobs.rings()
    }

    /// The doorbell the host rings after each frame, for a consumer that sleeps until one comes.
    pub fn doorbell(&mut self) -> &mut shm_ring_doorbell::Doorbell {
        &mut self.bell
    }

    /// Why the stream ended, as its end word says: [`STATE_OPEN`] while it runs.
    #[must_use]
    pub fn state(&self) -> u32 {
        self.frames.end()
    }
}

fn clone_owned(fd: &OwnedFd) -> Result<OwnedFd, RingError> {
    Ok(fd.try_clone().map_err(ShmError::from)?)
}

fn clone_all(fds: &[OwnedFd]) -> Result<Vec<OwnedFd>, RingError> {
    fds.iter().map(clone_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::{RingError, SharedLayout};
    use shm_ring::RingError as ShmError;

    #[test]
    fn a_shm_layout_refusal_crosses_typed_with_its_structure_and_both_values() {
        let ring = ShmError::Layout {
            what: "this ring",
            found: 1,
            reads: 2,
        };
        assert_eq!(
            RingError::from(ring),
            RingError::Layout {
                which: SharedLayout::Ring,
                found: 1,
                expected: 2,
            }
        );
        let marks = ShmError::Layout {
            what: "this marks page",
            found: 1,
            reads: 2,
        };
        assert_eq!(
            RingError::from(marks),
            RingError::Layout {
                which: SharedLayout::Marks,
                found: 1,
                expected: 2,
            }
        );
    }

    #[test]
    fn a_layout_refusal_says_what_it_is_in_the_words_the_shm_crate_uses() {
        let marks = RingError::from(ShmError::Layout {
            what: "this marks page",
            found: 1,
            reads: 2,
        });
        assert_eq!(
            marks.to_string(),
            "this marks page is layout 1; this build reads layout 2"
        );
        let ring = RingError::from(ShmError::Layout {
            what: "this ring",
            found: 1,
            reads: 2,
        });
        assert_eq!(
            ring.to_string(),
            "this ring is layout 1; this build reads layout 2"
        );
    }

    #[test]
    fn a_shm_error_that_is_not_a_layout_refusal_stays_text() {
        assert!(matches!(
            RingError::from(ShmError::Unsealed),
            RingError::Shm(_)
        ));
        let unknown = ShmError::Layout {
            what: "some other structure",
            found: 1,
            reads: 2,
        };
        assert!(matches!(RingError::from(unknown), RingError::Shm(_)));
    }
}
