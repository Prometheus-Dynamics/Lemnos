//! What a driver asks of a hardware block, a USB bus or a frame stream.
//!
//! Each trait has a Linux implementation, a microcontroller implementation
//! where the hardware exists, and a simulated one. Nothing here allocates, and
//! every result that has a length is written into a buffer the caller owns.

use core::time::Duration;

use crate::HalError;

/// A memory-mapped register window.
pub trait Registers {
    type Error: HalError;

    /// The window's size in bytes.
    fn size(&self) -> usize;
    fn read32(&mut self, offset: usize) -> Result<u32, Self::Error>;
    fn write32(&mut self, offset: usize, value: u32) -> Result<(), Self::Error>;

    /// Clears `clear`, then sets `set`, in one read-modify-write.
    fn modify32(&mut self, offset: usize, clear: u32, set: u32) -> Result<(), Self::Error> {
        let value = self.read32(offset)?;
        self.write32(offset, (value & !clear) | set)
    }

    /// Writes consecutive 32-bit registers starting at `offset`.
    fn write_block(&mut self, offset: usize, values: &[u32]) -> Result<(), Self::Error> {
        for (i, value) in values.iter().enumerate() {
            self.write32(offset + i * 4, *value)?;
        }
        Ok(())
    }
}

/// One or more interrupts delivered since the last event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptEvent {
    /// Interrupts delivered, so a slow reader can see what it missed.
    pub count: u32,
    pub timestamp_ns: u64,
}

/// An interrupt line.
pub trait Interrupt {
    type Error: HalError;

    fn enable(&mut self) -> Result<(), Self::Error>;
    fn disable(&mut self) -> Result<(), Self::Error>;
    /// Waits for an interrupt; `None` means the timeout passed first. A
    /// timeout of `None` waits without limit, and zero only checks.
    fn wait(&mut self, timeout: Option<Duration>) -> Result<Option<InterruptEvent>, Self::Error>;
}

/// Memory a block can reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaBuffer {
    pub id: u32,
    pub len: u64,
    /// The address as the block sees it.
    pub device_address: u64,
}

/// DMA memory. Every address a block is given comes from here.
pub trait DmaBuffers {
    type Error: HalError;

    fn allocate(&mut self, len: u64) -> Result<DmaBuffer, Self::Error>;
    fn release(&mut self, id: u32) -> Result<(), Self::Error>;
    fn write(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<(), Self::Error>;
    fn read(&mut self, id: u32, offset: u64, out: &mut [u8]) -> Result<(), Self::Error>;
    /// Hands the buffer to the block.
    fn sync_for_device(&mut self, id: u32) -> Result<(), Self::Error>;
    /// Takes the buffer back from the block.
    fn sync_for_cpu(&mut self, id: u32) -> Result<(), Self::Error>;
}

/// The clocks a block needs, by the index a board or chip table gives them. An index past the
/// last clock is `NotFound`, so a driver can take every clock the board names without knowing how
/// many it names.
pub trait Clocks {
    type Error: HalError;

    fn enable(&mut self, clock: u32) -> Result<(), Self::Error>;
    fn disable(&mut self, clock: u32) -> Result<(), Self::Error>;
    fn rate_hz(&mut self, clock: u32) -> Result<u64, Self::Error>;
    /// Asks for a rate and returns the one the clock settled on.
    fn set_rate_hz(&mut self, clock: u32, hz: u64) -> Result<u64, Self::Error>;
}

/// The reset lines of a block, by index the same way: an index past the last line is `NotFound`.
pub trait Reset {
    type Error: HalError;

    fn assert(&mut self, line: u32) -> Result<(), Self::Error>;
    fn deassert(&mut self, line: u32) -> Result<(), Self::Error>;
}

/// Most clocks or reset lines [`enable_clocks`] and [`pulse_resets`] go through.
pub const MAX_LINES: u32 = 32;

/// Turns on every clock `clocks` has, index 0 first, stopping at the first index that is
/// `NotFound` (or at [`MAX_LINES`]). Returns how many it turned on. Any other failure ends it.
pub fn enable_clocks<C: Clocks + ?Sized>(clocks: &mut C) -> Result<u32, C::Error> {
    for clock in 0..MAX_LINES {
        match clocks.enable(clock) {
            Ok(()) => {}
            Err(e) if e.kind() == crate::ErrorKind::NotFound => return Ok(clock),
            Err(e) => return Err(e),
        }
    }
    Ok(MAX_LINES)
}

/// Asserts every reset line `reset` has, index 0 first, then releases them in the same order:
/// the block starts from its reset state. Lines are counted as [`enable_clocks`] counts clocks.
/// Returns how many lines there are.
pub fn pulse_resets<R: Reset + ?Sized>(reset: &mut R) -> Result<u32, R::Error> {
    let mut lines = MAX_LINES;
    for line in 0..MAX_LINES {
        match reset.assert(line) {
            Ok(()) => {}
            Err(e) if e.kind() == crate::ErrorKind::NotFound => {
                lines = line;
                break;
            }
            Err(e) => return Err(e),
        }
    }
    for line in 0..lines {
        reset.deassert(line)?;
    }
    Ok(lines)
}

/// A serial port's parity bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Parity {
    /// No parity bit.
    #[default]
    None,
    /// The parity bit makes the count of ones even.
    Even,
    /// The parity bit makes the count of ones odd.
    Odd,
}

/// A serial port's stop bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StopBits {
    /// One stop bit.
    #[default]
    One,
    /// Two stop bits.
    Two,
}

/// How a serial port frames its bytes: always 8 data bits, at `baud`, with a parity bit or none,
/// and one or two stop bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UartFormat {
    pub baud: u32,
    pub parity: Parity,
    pub stop_bits: StopBits,
}

impl UartFormat {
    /// 8N1 at `baud`, the frame a port opens with.
    pub const fn new(baud: u32) -> Self {
        Self {
            baud,
            parity: Parity::None,
            stop_bits: StopBits::One,
        }
    }
}

/// A serial port. It opens as 8N1 at a rate the backend chooses, until the driver configures it.
pub trait Uart {
    type Error: HalError;

    /// Sets the rate and the frame. A rate or frame the port can't do is `InvalidInput`.
    fn configure(&mut self, format: UartFormat) -> Result<(), Self::Error>;
    fn write(&mut self, data: &[u8]) -> Result<usize, Self::Error>;
    /// Returns what arrived, which is 0 bytes when the timeout passed first.
    fn read(&mut self, out: &mut [u8], timeout: Duration) -> Result<usize, Self::Error>;
}

/// One filled buffer, ready for the consumer. `Default` is all zeros; build one as
/// `StreamFrame { buffer, bytes, ..Default::default() }` so a field added later keeps compiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamFrame {
    pub buffer: u32,
    pub bytes: u32,
    pub sequence: u64,
    /// Means something only to the producer and the consumer.
    pub identity: u64,
    /// When the frame was made, in nanoseconds on the host's monotonic clock
    /// (`CLOCK_MONOTONIC` on Linux); 0 when the producer has no time for it.
    pub timestamp_ns: u64,
    /// When the entry ended (the producer's end of it: a capture's end of frame, or a block's
    /// finish), on the same clock; 0 when the producer has no time for the end. Never a guess from
    /// the start.
    pub end_ns: u64,
}

/// What became of a frame a producer announced at its start: see
/// [`StreamEndpoint::publish_start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartState {
    /// The frame began: the producer is writing it into the buffer now, and it is published in
    /// that buffer with that sequence when it is whole.
    Started,
    /// The frame that began will not be published: it was cut short, lost, or the producer
    /// stopped. Nothing more comes of that start.
    Abandoned,
}

/// A frame in progress: the buffer it is being written into, the sequence it will be published
/// with, and when it began (`CLOCK_MONOTONIC` ns on Linux, the frame's own start, not the time of
/// publishing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamStart {
    pub buffer: u32,
    pub sequence: u64,
    pub start_ns: u64,
    pub state: StartState,
}

#[cfg(all(feature = "std", unix))]
extern crate std;

/// Nothing: there is no value of this type, so no handle can be made here.
#[cfg(not(all(feature = "std", unix)))]
type HandleInner<'a> = (!, core::marker::PhantomData<&'a ()>);

/// One buffer of a stream lent to a job of another stream: the buffer's handle, and the length of
/// the entry it holds.
#[derive(Debug, Clone)]
pub struct LentBuffer<'a> {
    /// The buffer's memory, shared with the holder for as long as this lives.
    pub handle: BufferHandle<'a>,
    /// The entry's length, across its planes.
    pub bytes: u32,
    /// The generation of the memory the handle is, which keys a block's pin cache: a memory
    /// replaced by the producer has a new one.
    pub generation: u32,
}

/// What a lend answers: the frame lent, or why it could not be (the reasons the job's end names).
#[derive(Debug, Clone)]
pub enum Lend<'a> {
    /// The buffer holds the frame, and is lent until it is unlent.
    Lent(LentBuffer<'a>),
    /// The buffer is not published, or is already lent: busy, a reason the job's end names `busy`.
    Busy,
    /// The buffer holds a frame, but not the identity asked for: `identity-mismatch`.
    IdentityMismatch,
}

/// A buffer of one stream lent to a job of another stream, for a block that only reads it. The job
/// names the buffer, never a descriptor, and the stream it is lent from is the one the board names
/// for the lending device. The holder of the stream answers with the buffer's handle for the entry it
/// is publishing as `identity`, and the block gives the buffer back with [`unlend`](Self::unlend). A
/// buffer is lent to one block at a time, and a lent buffer is never taken back for the producer's
/// next entry until it is unlent.
pub trait LendSource {
    /// Every stream's errors have the kinds' meaning, so a default here can refuse.
    type Error: HalError + From<crate::ErrorKind>;

    /// Lends `buffer` for the frame `identity`: its handle and length, when the buffer holds that
    /// frame and is not already lent. `Ok(None)` when it can't be lent now: not published, another
    /// frame, or lent already. Allocates nothing.
    fn lend(&mut self, buffer: u32, identity: u64) -> Result<Lend<'static>, Self::Error>;

    /// Gives `buffer` back, lent for `identity`. Refused (`InvalidInput`) for a buffer not lent.
    fn unlend(&mut self, buffer: u32, identity: u64) -> Result<(), Self::Error>;

    /// How many upstreams lend: every device whose link names the block, in board order, source 0
    /// first. At most [`MAX_LEND_SOURCES`]. A source with no stream yet still counts.
    fn sources(&self) -> u8 {
        1
    }

    /// As [`lend`](Self::lend), from upstream `source`. The default is the one upstream: source 0
    /// is [`lend`](Self::lend), and any other is refused (`InvalidInput`).
    fn lend_from(
        &mut self,
        source: u8,
        buffer: u32,
        identity: u64,
    ) -> Result<Lend<'static>, Self::Error> {
        if source != 0 {
            return Err(crate::ErrorKind::InvalidInput.into());
        }
        self.lend(buffer, identity)
    }

    /// As [`unlend`](Self::unlend), to upstream `source`, as [`lend_from`](Self::lend_from) took it.
    fn unlend_from(&mut self, source: u8, buffer: u32, identity: u64) -> Result<(), Self::Error> {
        if source != 0 {
            return Err(crate::ErrorKind::InvalidInput.into());
        }
        self.unlend(buffer, identity)
    }
}

/// The most upstreams one block's lend reads: a board linking more devices to one block is refused.
pub const MAX_LEND_SOURCES: u8 = 4;

/// What names a buffer on a host that has file descriptors.
#[cfg(all(feature = "std", unix))]
#[derive(Debug, Clone)]
enum HandleInner<'a> {
    /// A descriptor the caller holds for as long as the borrow.
    Borrowed(std::os::fd::BorrowedFd<'a>),
    /// A buffer's dma-buf out of an attachment's descriptor set, shared with the stream. The
    /// handle keeps the set open: the dma-buf is released when the last handle to it drops.
    Shared(std::sync::Arc<[std::os::fd::OwnedFd]>, usize),
}

/// One stream buffer's memory, in the form hardware takes it. On a host with file descriptors it
/// is the buffer's dma-buf descriptor: one dma-buf per buffer, holding the whole buffer from its
/// first byte. Nowhere else can one be made, so a stream there answers
/// [`StreamEndpoint::buffer_handle`] without one.
///
/// A handle either borrows a descriptor its caller holds, or owns a share of the stream's
/// descriptors (from [`StreamEndpoint::buffer_handle`]). Holding a shared handle keeps the
/// attachment's dma-bufs open, so a driver that keeps one for a job holds that memory until the
/// job ends, and when the consumer has gone the memory goes with the last handle. Making one
/// clones an `Arc`: no system call, and no allocation.
///
/// Without file descriptors (`no_std`, or not Unix) no handle exists.
#[cfg_attr(not(all(feature = "std", unix)), derive(Debug, Clone, Copy))]
#[cfg_attr(all(feature = "std", unix), derive(Debug, Clone))]
pub struct BufferHandle<'a> {
    #[cfg_attr(
        not(all(feature = "std", unix)),
        expect(dead_code, reason = "no handle exists here, so nothing reads one")
    )]
    inner: HandleInner<'a>,
}

#[cfg(all(feature = "std", unix))]
impl<'a> BufferHandle<'a> {
    /// The buffer's dma-buf. It is as large as the stream's buffers or larger (a heap rounds
    /// up), so check what hardware is told to write against its real size, not the stream's.
    /// Valid for as long as the handle is.
    #[must_use]
    pub fn fd(&self) -> std::os::fd::BorrowedFd<'_> {
        match &self.inner {
            HandleInner::Borrowed(fd) => *fd,
            HandleInner::Shared(set, index) => std::os::fd::AsFd::as_fd(&set[*index]),
        }
    }

    /// A handle that shares `set`'s descriptor `index` (a buffer's dma-buf, by its index in the
    /// set). `None` when `index` is outside `set`.
    #[must_use]
    pub fn shared(set: std::sync::Arc<[std::os::fd::OwnedFd]>, index: usize) -> Option<Self> {
        (index < set.len()).then_some(Self {
            inner: HandleInner::Shared(set, index),
        })
    }
}

#[cfg(all(feature = "std", unix))]
impl<'a> From<std::os::fd::BorrowedFd<'a>> for BufferHandle<'a> {
    fn from(fd: std::os::fd::BorrowedFd<'a>) -> Self {
        Self {
            inner: HandleInner::Borrowed(fd),
        }
    }
}

#[cfg(all(feature = "std", unix))]
impl std::os::fd::AsFd for BufferHandle<'_> {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.fd()
    }
}

/// What a stream's buffers are made of. It is fixed when the stream is declared, so a driver
/// can ask before any consumer has attached and refuse a stream it can't work on when it binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferKind {
    /// Plain memory shared with the consumer: `write` and `read` are the only way into it, and
    /// [`StreamEndpoint::buffer_handle`] answers `Unsupported`.
    Plain,
    /// Every buffer is behind a handle hardware can take (a dma-buf, on a host with file
    /// descriptors): [`StreamEndpoint::buffer_handle`] lends it while a consumer is attached.
    /// `write` and `read` reach the same memory.
    Handles,
}

/// The producer's end of a stream of buffers. Whoever opened the stream reads
/// the other end.
///
/// A producer that fails stalls its streams through its driver's health, which the host reads
/// after the driver's ticks only (see `Lifecycle::health` in `lemnos-core`): a producer must keep
/// ticking while it streams to have a failure between calls seen.
pub trait StreamEndpoint {
    /// Every stream's errors have the kinds' meaning, so a default here can refuse.
    type Error: HalError + From<crate::ErrorKind>;

    fn buffer_count(&self) -> u32;
    /// Whether `buffer` was taken on the memory in place now: the attached consumer's, or, on a
    /// stream kept on standby, the memory waiting for the next consumer. `false` when there is
    /// no memory in place, and when the memory the buffer was taken on has gone (its consumer
    /// left), whether or not other memory has come: publishing the buffer then reaches no one,
    /// and that is how to give it up. One taken afterwards is current again.
    ///
    /// On a stream kept on standby (`standby = true` in the board file) memory is in place while
    /// no consumer is attached, so a producer fills buffers then as at any other time. A frame
    /// published with nobody attached is kept, the newest only, and goes to the next consumer
    /// the moment it attaches, on that same memory: nothing is copied. The memory a consumer
    /// leaves goes with it, and fresh memory takes its place.
    ///
    /// This is how a producer that holds buffers for a consumer (a job's buffers, named by
    /// number) sees that the consumer it held them for is no longer the one there, on any kind
    /// of stream: `write` and `read` reach whatever consumer is attached, and only a stream
    /// with handles says so through [`buffer_handle`](Self::buffer_handle). Refused, as
    /// `write` is, for a buffer the producer doesn't hold. Allocates nothing.
    fn buffer_current(&self, buffer: u32) -> Result<bool, Self::Error>;
    /// What the stream's buffers are. The answer never changes for a stream, with or without a
    /// consumer, so a driver whose hardware takes buffers only by handle asks once when it
    /// binds and refuses [`BufferKind::Plain`] there.
    fn buffer_kind(&self) -> BufferKind;
    /// Passes a filled buffer to the consumer.
    fn publish(&mut self, frame: StreamFrame) -> Result<(), Self::Error>;
    /// Ends a job with no result, a refusal or a timeout: the consumer gets the job's end with
    /// `identity` and `reason` (a nonzero `lemnos_wire::ring::reason` word), in order with the
    /// frames, and no buffer. `end_ns` is the end's time on the monotonic clock, 0 for none.
    /// Nothing is published when no consumer is attached, and it is counted as dropped. A stream
    /// that cannot say so refuses, rather than leaving the consumer waiting on the identity.
    fn publish_job_end(
        &mut self,
        identity: u64,
        reason: u32,
        end_ns: u64,
    ) -> Result<(), Self::Error> {
        let _ = (identity, reason, end_ns);
        Err(crate::ErrorKind::Unsupported.into())
    }
    /// Says, ahead of the frame, that a frame began or that one that began will not come (see
    /// [`StreamStart`]): for a consumer that reads a frame while it is still being written. The
    /// buffer is one the producer holds. It never changes what `publish` does: the frame, when
    /// whole, is published as any other. Nothing is said when no consumer is attached, and that is
    /// not an error. Allocates nothing. A stream that cannot say so refuses with `Unsupported`,
    /// and a producer goes on without it.
    fn publish_start(&mut self, start: StreamStart) -> Result<(), Self::Error> {
        let _ = start;
        Err(crate::ErrorKind::Unsupported.into())
    }
    /// The next buffer the consumer has returned, if any. This is collection: finding none is
    /// nothing, and is not counted as a refusal.
    fn next_buffer(&mut self) -> Result<Option<u32>, Self::Error>;
    /// A buffer for a result the producer is about to publish. On a job-driven stream a `None`
    /// is a job that could not start, and the host counts it as refused. A producer that only
    /// collects returned buffers calls [`next_buffer`](Self::next_buffer) instead. The default
    /// is `next_buffer`.
    fn ask_buffer(&mut self) -> Result<Option<u32>, Self::Error> {
        self.next_buffer()
    }
    /// Copies the consumer's next job into `out` and returns its length. What
    /// the bytes mean is between the driver and the consumer.
    fn next_job(&mut self, out: &mut [u8]) -> Result<Option<usize>, Self::Error>;
    /// Whether a job's arrival wakes the producer, so a producer that serves jobs need not look
    /// for them on a timer while this is true. It is true while no consumer is attached (nobody
    /// can post, and a consumer attaching makes the producer's tick due at once) and while the
    /// attached consumer rings the job doorbell when it posts (a [`next_job`](Self::next_job) that
    /// finds none leaves the producer asleep on the doorbell, and the next post wakes its tick).
    /// The default is `false`: a stream that cannot say is looked at on the producer's timer.
    fn jobs_wake(&self) -> bool {
        false
    }
    /// Copies `data` into `buffer` at `offset`, for a producer whose hardware doesn't fill the
    /// buffer itself. `false` when no consumer is attached, so there was nowhere for it to land.
    /// Refused for a buffer the producer doesn't hold (taken with `next_buffer` and not yet
    /// published) and for a range outside the buffer. Allocates nothing.
    fn write(&mut self, buffer: u32, offset: usize, data: &[u8]) -> Result<bool, Self::Error>;
    /// Copies from `buffer` at `offset` into `out`, for a producer whose consumer hands it input
    /// in a buffer (a job's configuration, an image to work on). `false` when no consumer is
    /// attached. Refused for a buffer the producer doesn't hold and for a range outside the
    /// buffer. The consumer shares this memory and can change it at any time, so read once and
    /// check the copy, never the buffer. Allocates nothing.
    fn read(&mut self, buffer: u32, offset: usize, out: &mut [u8]) -> Result<bool, Self::Error>;
    /// Borrows `buffer`'s memory in the form hardware takes it, for a producer whose hardware
    /// reads or fills the buffer itself. On a stream whose buffers are several planes, this is
    /// plane 0's: see [`plane_handle`](Self::plane_handle). Allocates nothing.
    ///
    /// - `Ok(Some(handle))`: the buffer is behind `handle`, on the memory in place now: a
    ///   consumer's, or the memory a stream kept on standby holds for the next one.
    /// - `Ok(None)`: nothing is behind the buffer now. No memory is in place, or the memory the
    ///   buffer was taken on has gone with its consumer. Publishing the buffer reaches no one,
    ///   and that is how to give it up; one taken afterwards has a handle again.
    /// - An error of kind [`Unsupported`](crate::ErrorKind::Unsupported): this stream's buffers
    ///   have no handles (plain shared memory, a microcontroller). `write` and `read` are the
    ///   only way into them.
    /// - Refused, as `write` is, for a buffer the producer doesn't hold.
    ///
    /// `write` and `read` reach the same memory as the handle does, so a producer that fills a
    /// buffer in software needn't ask which kind of stream it has.
    ///
    /// How long things last:
    ///
    /// - The borrow ends at the endpoint's next `&mut` call. Hardware that works past that needs
    ///   its own hold on the memory: the kernel takes one when it is given the descriptor in a
    ///   request, and a duplicate of the descriptor is one. Either keeps the memory alive for as
    ///   long as it is held, whatever the stream does meanwhile, so hardware can never be left
    ///   writing memory that was freed or given to someone else. The worst a late write does is
    ///   land where nobody reads it.
    /// - Hardware must have finished with a buffer before it is published. After `publish` the
    ///   consumer reads the buffer, and may hand it back to be taken again.
    /// - A handle is good for one taking of the buffer. A stream's memory is made anew for each
    ///   consumer, so buffer 3 of this consumer and buffer 3 of the next are different memory:
    ///   ask again for every buffer `next_buffer` gives, and keep no handle by buffer number.
    ///   Memory handed to hardware under a consumer that has since gone stays that consumer's
    ///   alone. The next consumer never sees it, and it never sees the next consumer's.
    /// - The consumer shares the memory and can change it at any time, as with `read`: hardware
    ///   given a consumer's image must take nothing in it on trust.
    fn buffer_handle(&self, buffer: u32) -> Result<Option<BufferHandle<'_>>, Self::Error>;
    /// How many memory planes each buffer is: 1 unless the board file gives the stream
    /// `planes`, for hardware that writes one frame to several places of its own (a V4L2
    /// format with several memory planes). Never changes for a stream.
    fn planes(&self) -> u32 {
        1
    }
    /// Where plane `plane` starts in a buffer as `write` and `read` address it: the planes
    /// before it, end to end. `None` for a plane the buffers don't have. Allocates nothing.
    fn plane_offset(&self, plane: u32) -> Option<usize> {
        (plane == 0).then_some(0)
    }
    /// Borrows plane `plane` of `buffer` in the form hardware takes it, with everything
    /// [`buffer_handle`](Self::buffer_handle) says: each plane is its own dma-buf, holding
    /// that plane from its first byte, at least as long as the board file gives it (a heap
    /// rounds up). Plane 0 is what `buffer_handle` lends. Refused for a plane the buffers
    /// don't have. Allocates nothing.
    fn plane_handle(
        &self,
        buffer: u32,
        plane: u32,
    ) -> Result<Option<BufferHandle<'_>>, Self::Error> {
        if plane == 0 {
            self.buffer_handle(buffer)
        } else {
            Err(crate::ErrorKind::InvalidInput.into())
        }
    }
    /// Ends the attached consumer's stream as faulted, for a consumer that broke the rules of
    /// what it posts: bytes on the job queue that are no job of the driver's contract. It is the
    /// same end a consumer that corrupts the ring gets. The consumer sees its stream faulted
    /// and has to attach again to carry on; the jobs it had posted are gone with it and
    /// everything it held comes back free. Nothing else is touched: the producer keeps its end
    /// and the next consumer starts clean.
    ///
    /// Buffers the producer holds were taken under the consumer that is now gone, so nothing is
    /// behind them: publish each to give it up, as for a consumer that left by itself. Does
    /// nothing when no consumer is attached. Allocates nothing.
    fn fault_consumer(&mut self) -> Result<(), Self::Error>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbSpeed {
    Unknown,
    Low,
    Full,
    High,
    Super,
    SuperPlus,
}

/// Where a device is plugged in right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbDeviceId {
    pub bus: u8,
    pub address: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbDeviceInfo {
    pub id: UsbDeviceId,
    pub vendor: u16,
    pub product: u16,
    pub class: u8,
    pub speed: UsbSpeed,
}

/// The fields of a control transfer other than its data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlSetup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
}

impl ControlSetup {
    /// Bit 7 of `request_type`: the data stage goes from the device to the host.
    pub const DIRECTION_IN: u8 = 0x80;

    /// Whether the data stage, if there is one, goes from the device to the host.
    pub const fn is_in(&self) -> bool {
        self.request_type & Self::DIRECTION_IN != 0
    }
}

/// One packet of an isochronous transfer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IsoPacket {
    /// Bytes this packet may carry, set by the caller.
    pub capacity: u32,
    /// Bytes it did carry, set by the transfer.
    pub received: u32,
    /// Whether the packet arrived intact.
    pub ok: bool,
}

/// This board's USB host: finds what's plugged in and opens it.
pub trait UsbHost {
    type Error: HalError;
    type Device: UsbDevice<Error = Self::Error>;

    /// Fills `out` and returns how many devices there are, which may be more
    /// than fit.
    fn enumerate(&mut self, out: &mut [UsbDeviceInfo]) -> Result<usize, Self::Error>;
    fn open(&mut self, id: UsbDeviceId) -> Result<Self::Device, Self::Error>;
}

/// An opened USB device.
pub trait UsbDevice {
    type Error: HalError;

    fn config_descriptor(&mut self, index: u8, out: &mut [u8]) -> Result<usize, Self::Error>;
    /// Resets the device at its port. What the caller sees is one of three things:
    ///
    /// - `Ok`: the device took the reset and is still the device this handle opened, with the
    ///   descriptors it had. The handle is good and its interface claims stand. The device is in
    ///   its default state, so set any alternate setting again; a host may or may not put them
    ///   back.
    /// - An error of kind [`Unavailable`](crate::ErrorKind::Unavailable): this handle's device is
    ///   no longer there. The reset made it leave the bus or come back as a different device
    ///   (what a firmware load ends in), or it had already gone; a host can't always tell these
    ///   apart, so neither can the caller. The handle is dead for good: every later call on it,
    ///   `reset` included, fails with `Unavailable`. Drop it. Whatever the device is now is
    ///   opened afresh.
    /// - Any other error: the reset was not carried out. The handle is as it was and the call
    ///   can be made again.
    ///
    /// Allocates nothing.
    fn reset(&mut self) -> Result<(), Self::Error>;
    /// Takes `interface` away from a driver of the host's own that is bound to it (a kernel
    /// driver), so that [`claim_interface`](Self::claim_interface) no longer finds it `Busy`.
    /// This does not claim the interface.
    ///
    /// `Ok` when no such driver is bound afterwards, which includes when none was bound before
    /// and a host that has no drivers of its own. A claim held through a handle, this one or
    /// another, is not a kernel driver and is left alone.
    ///
    /// Nothing puts the driver back: not [`release_interface`](Self::release_interface), not
    /// dropping the handle. The interface stays unbound until the host binds it again, which a
    /// reset or a replug can do, so detach again before claiming after either.
    ///
    /// Allocates nothing.
    fn detach_kernel_driver(&mut self, interface: u8) -> Result<(), Self::Error>;
    /// Claims `interface` for this handle. `Busy` when something else holds it, a driver of the
    /// host's own included: see [`detach_kernel_driver`](Self::detach_kernel_driver).
    fn claim_interface(&mut self, interface: u8) -> Result<(), Self::Error>;
    fn release_interface(&mut self, interface: u8) -> Result<(), Self::Error>;
    fn set_alternate(&mut self, interface: u8, alternate: u8) -> Result<(), Self::Error>;
    fn control_in(
        &mut self,
        setup: ControlSetup,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    fn control_out(
        &mut self,
        setup: ControlSetup,
        data: &[u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    fn bulk_in(
        &mut self,
        endpoint: u8,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    fn bulk_out(
        &mut self,
        endpoint: u8,
        data: &[u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    fn interrupt_in(
        &mut self,
        endpoint: u8,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    /// Starts an isochronous stream from the IN `endpoint`: `transfers` transfers of `packets`
    /// packets each, every packet room for `packet_bytes`, are queued with the host controller
    /// now, and each one [`iso_in_next`](Self::iso_in_next) hands over is queued again at once.
    /// So the controller always has transfers queued, and no service interval goes by between
    /// two of them with nothing to take the device's packet, however long the caller takes
    /// between calls, up to `transfers - 1` transfers' time.
    ///
    /// `InvalidInput` for `transfers` of 0 or over [`MAX_ISO_TRANSFERS`], `packets` of 0 or
    /// over [`MAX_ISO_PACKETS`], or `packet_bytes` of 0 or over [`MAX_ISO_PACKET_BYTES`]. `Busy`
    /// while a stream is started: stop it first. Nothing is queued after an error. The memory
    /// the stream needs is taken here; nothing after this allocates.
    fn iso_in_start(
        &mut self,
        endpoint: u8,
        transfers: u8,
        packets: u16,
        packet_bytes: u32,
    ) -> Result<(), Self::Error>;
    /// Takes the oldest transfer of the stream once it is done, waiting at most `timeout`, and
    /// queues it again. Packet `i` lands at `i * packet_bytes` in `data` and is described by
    /// `packets[i]`: its `capacity` is `packet_bytes`, its `received` how many bytes came, and
    /// `ok` whether they came intact. A packet that came short leaves the rest of its room as
    /// it was.
    ///
    /// `packets` holds exactly the stream's `packets`, and `data` at least `packets *
    /// packet_bytes` bytes, or this is `InvalidInput` and the stream is left as it is; so is a
    /// call with no stream started. `Timeout` when nothing was done in time: the stream goes
    /// on, and nothing is lost but what the device sent while every transfer was done and not
    /// yet taken. `Unavailable` when the device has gone, for good as for any call. Any other
    /// error says the transfer failed as a whole; it is queued again all the same, and the
    /// next call goes on with the one after it. Allocates nothing.
    fn iso_in_next(
        &mut self,
        data: &mut [u8],
        packets: &mut [IsoPacket],
        timeout: Duration,
    ) -> Result<(), Self::Error>;
    /// Takes every transfer of the stream back from the controller, and waits until it has
    /// let go of them. `Ok`, doing nothing, with no stream started. Dropping the device does
    /// this too. Allocates nothing.
    fn iso_in_stop(&mut self) -> Result<(), Self::Error>;
}

/// The most transfers an isochronous stream keeps queued ([`UsbDevice::iso_in_start`]).
pub const MAX_ISO_TRANSFERS: u8 = 16;
/// The most packets in one isochronous transfer.
pub const MAX_ISO_PACKETS: u16 = 64;
/// The most bytes one isochronous packet carries: three transactions of 1024 bytes in one
/// high-speed microframe.
pub const MAX_ISO_PACKET_BYTES: u32 = 3 * 1024;

/// The bytes an isochronous endpoint moves in one service interval, from its `wMaxPacketSize`:
/// the packet size in bits 0 to 10 times the transactions per microframe, one more than bits
/// 11 and 12 say (at high speed; always one at full speed, where those bits are 0).
#[must_use]
pub const fn iso_interval_bytes(max_packet: u16) -> u32 {
    let size = (max_packet & 0x7ff) as u32;
    let transactions = ((max_packet >> 11) & 3) as u32 + 1;
    size * transactions
}

/// Whether an isochronous stream's shape is one [`UsbDevice::iso_in_start`] takes.
#[must_use]
pub const fn iso_shape_ok(transfers: u8, packets: u16, packet_bytes: u32) -> bool {
    transfers != 0
        && transfers <= MAX_ISO_TRANSFERS
        && packets != 0
        && packets <= MAX_ISO_PACKETS
        && packet_bytes != 0
        && packet_bytes <= MAX_ISO_PACKET_BYTES
}

/// What an [`UsbFunction::enable`] did with a session an earlier function on the same controller
/// parked ([`UsbFunction::park`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TookUp {
    /// The parked session was taken up as it was: the gadget stayed bound, the endpoints a holder
    /// has keep working, and the session's state (configured, suspended, a request pending) is
    /// told again as events, first.
    Adopted,
    /// The parked session described other descriptors: it was taken down, and the function was
    /// enabled fresh. A holder's endpoints are gone with it.
    Replaced,
}

/// What happened on the wire to this board acting as a USB device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbFunctionEvent {
    /// The host chose the configuration. Endpoints carry data from now on, none of them halted.
    Configured,
    /// The configuration is no longer in force: the host chose configuration 0, reset the bus,
    /// or the cable was pulled. A backend can't always tell these apart, so neither can the
    /// function. Endpoints carry nothing until the next [`Configured`](Self::Configured), and a
    /// control request that was pending is gone.
    Deconfigured,
    /// The bus went idle. Nothing moves until [`Resumed`](Self::Resumed); the configuration
    /// stands.
    Suspended,
    Resumed,
    /// A control request for the function to answer. It is pending until it is answered with
    /// [`UsbFunction::control_in`] or [`UsbFunction::control_out`], refused with
    /// [`UsbFunction::control_stall`], or abandoned by the host.
    Setup {
        setup: ControlSetup,
        /// `wLength`: how many bytes the data stage may carry, and 0 when there is none. It
        /// bounds what `control_in` sends and is what `control_out` takes.
        length: u16,
    },
}

/// The traffic counts of a USB function's network interface, as the kernel keeps them: what a
/// stall watch sets against each other. A transmit count that stands still while the interface
/// has carrier and has something to send is an IN path that no longer moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetCounters {
    /// The host has the network function's data interface selected (the link is up).
    pub carrier: bool,
    /// Packets the host took from the board, counted as each transfer completed.
    pub tx_packets: u64,
    /// Packets the board took from the host.
    pub rx_packets: u64,
    /// Packets the interface failed to send.
    pub tx_errors: u64,
    /// Packets the interface dropped before sending.
    pub tx_dropped: u64,
}

/// This board appearing as a USB device.
///
/// # States
///
/// A function is disabled until [`enable`](Self::enable) succeeds and after
/// [`disable`](Self::disable). While it is disabled every call but `enable` and `disable` fails
/// with [`Unavailable`](crate::ErrorKind::Unavailable).
///
/// While it is enabled the host decides the rest. Endpoints carry data only between a
/// [`Configured`](UsbFunctionEvent::Configured) and the next
/// [`Deconfigured`](UsbFunctionEvent::Deconfigured); outside that, [`read`](Self::read),
/// [`write`](Self::write) and [`set_halt`](Self::set_halt) fail with `Unavailable`. While the
/// bus is suspended nothing moves, so a transfer runs into its timeout.
///
/// # A host reset or a cable pull
///
/// Neither disables the function, and neither needs `enable` again:
///
/// - [`next_event`](Self::next_event) reports `Deconfigured` if the function was configured.
/// - A `read` or `write` under way ends with `Unavailable`, and so does every one after it
///   until the next `Configured`. Bytes of the transfer that was cut are lost.
/// - A pending control request is gone: answering or stalling it fails with `Unavailable`.
/// - Every endpoint halt is cleared.
/// - When the host comes back and configures the function, `Configured` is reported and the
///   endpoints work again, with the descriptors `enable` was given.
///
/// When the controller itself lets go of the function (it was taken away, or switched to
/// another role), `next_event` fails with `Unavailable` and keeps failing: the function is
/// enabled in name only. Call `disable`, then `enable` once the controller is back; `enable`
/// says whether it is. A handle is never dead for good: `disable` then `enable` always starts
/// over.
///
/// # What the backend answers
///
/// The backend answers the requests any USB device answers from what `enable` was given
/// (`GET_DESCRIPTOR`, `SET_ADDRESS`, `SET_CONFIGURATION`, `GET_STATUS` and the like), and the
/// host's `CLEAR_FEATURE(ENDPOINT_HALT)`. The function sees the rest as
/// [`Setup`](UsbFunctionEvent::Setup): class and vendor requests, and standard requests to an
/// interface or endpoint that the backend does not answer.
///
/// A backend whose controller assigns them may show the host other endpoint addresses,
/// interface numbers and string indexes than the descriptors carry. The function always uses
/// the ones it gave: in `read`, `write` and `set_halt`, and in the `index` of a request sent to
/// one of its interfaces or endpoints.
///
/// # Isochronous endpoints and alternate settings
///
/// An isochronous endpoint moves one service interval's bytes at a time, with no handshake
/// and no retry. On one:
///
/// - Each [`write`](Self::write) is what goes out in one service interval: at most the
///   endpoint's bytes per interval ([`iso_interval_bytes`] of its descriptor at the speed in
///   force; the larger of the two speeds' when the backend can't tell which), else
///   `InvalidInput` and nothing is taken. The backend keeps several writes queued with the
///   controller, so one is there at each interval while the function prepares the next: a
///   write returns as soon as its bytes are queued, and `Timeout` only when every place in
///   the queue is still taken. Bytes the host did not ask for in time are dropped, and a
///   write that failed is not reported: the next interval carries the next write.
/// - Each [`read`](Self::read) is what came in one service interval, oldest first. `data`
///   must hold the endpoint's bytes per interval, else `InvalidInput`. The backend keeps
///   several reads queued, so what the host sends between two calls is kept while there is
///   room.
/// - [`set_halt`](Self::set_halt) is `Unsupported`.
///
/// Interfaces may have alternate settings, and the host picks one with `SET_INTERFACE`. An
/// isochronous endpoint goes in a setting other than 0, so the default setting reserves no
/// bandwidth. A backend either answers `SET_INTERFACE` and `GET_INTERFACE` itself, and may then
/// report [`Configured`](UsbFunctionEvent::Configured) again when the setting changes, or hands
/// them to the function as [`Setup`](UsbFunctionEvent::Setup) events like any other request.
/// Either way a function that needs to know when to start streaming can learn it from its own
/// class requests. A backend may limit how many settings an
/// interface has, or take an endpoint in only one setting of the configuration, and refuses a
/// set beyond that in `enable` with `Unsupported`.
///
/// Nothing here allocates once `enable` has returned.
pub trait UsbFunction {
    type Error: HalError;

    /// Presents `descriptors` to the host and connects. The bytes are a descriptor set in the
    /// layout [`UsbDescriptors`](crate::usb_descriptors::UsbDescriptors) defines and checks;
    /// a set that fails the check is `InvalidInput` and nothing is presented. A valid set the
    /// controller can't carry (an endpoint it doesn't have, a descriptor its framework
    /// refuses) is `Unsupported` or `InvalidInput`, and nothing is presented either.
    ///
    /// `Busy` when the function is already enabled: `disable` it first. `NotFound` when the
    /// controller, or something the board has to set up for it, isn't there. After any error
    /// the function is disabled and nothing of the attempt is left behind, so `enable` can be
    /// called again.
    fn enable(&mut self, descriptors: &[u8]) -> Result<(), Self::Error>;
    /// Disconnects from the host and forgets the descriptors. `Ok` on a function that is
    /// already disabled. A pending control request and every halt go with it.
    fn disable(&mut self) -> Result<(), Self::Error>;
    /// Takes the function off its controller and keeps what it was enabled with, as a
    /// controller that lets go does: the endpoints a holder borrowed stay valid, and the next
    /// [`enable`](Self::enable) with the same descriptors binds again on them, off the bus long
    /// enough for a host that held the device configured to enumerate it again. Nothing is
    /// described to the kernel again, so no holder has to let go first. What a driver uses to
    /// reset a controller that stopped completing transfers with nothing said. A function that
    /// keeps nothing across a let-go disables instead (the default).
    fn restart(&mut self) -> Result<(), Self::Error> {
        self.disable()
    }
    /// The network interface the host side of the function's NCM network function got, written
    /// into `into` as text, once [`enable`](Self::enable) has bound the gadget: its length, or
    /// `None` when the function has no NCM function or the backend cannot say. Read after the
    /// bind, because the kernel names the interface then. `into` holds
    /// [`MAX_IFNAME`](crate::usb_descriptors::MAX_IFNAME) bytes. Never waits.
    ///
    /// The default says nothing, so a function that has no network interface needs no change.
    fn interface_name(&mut self, into: &mut [u8]) -> Result<Option<usize>, Self::Error> {
        let _ = into;
        Ok(None)
    }
    /// Whether the gadget [`enable`](Self::enable) bound carries a USB serial string: `Some(true)`
    /// when it does, `Some(false)` when it has none, `None` when the backend cannot say (or the
    /// function is not enabled). Read after the bind, as the function's own setup, not the
    /// settings it was asked for, decides it. Never waits.
    ///
    /// The default says nothing, so a function that has no such string needs no change.
    fn serial_string_set(&mut self) -> Result<Option<bool>, Self::Error> {
        Ok(None)
    }
    /// The traffic counts of the function's network interface (its NCM function), read now: `None`
    /// when the function has no network interface, is not enabled, or the backend cannot read
    /// them. Never waits. The default says nothing.
    fn net_counters(&mut self) -> Result<Option<NetCounters>, Self::Error> {
        Ok(None)
    }
    /// Sends one small datagram out of the function's network interface, so that a working IN path
    /// moves the transmit count ([`net_counters`](Self::net_counters)). It goes to the link's
    /// all-nodes address and a port nothing serves, so it asks nothing of the host. `Ok(true)` when
    /// it was handed to the interface, `Ok(false)` when the interface cannot send one (no network
    /// interface, or no address family to send it with). Never waits. The default sends nothing.
    fn net_probe(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// How many interrupts the controller has raised since the system started, read now, for
    /// the record of a stall: an IN endpoint the host polls and the controller never answers
    /// shows as interrupts that keep coming while nothing moves, or none at all. `None` when the
    /// backend cannot say. Never waits. The default says nothing.
    fn controller_interrupts(&mut self) -> Result<Option<u64>, Self::Error> {
        Ok(None)
    }
    /// Takes a look at the controller's registers, now, into the backend's record of the last few
    /// looks, for the record of a stall: what the controller showed in the checks before it. Read
    /// only, and only the registers the system's description lists for the controller; a controller
    /// whose clock or power is off at that moment is not read, and the record keeps the refusal.
    /// `Ok(true)` when a look was taken (read or refused), `Ok(false)` when the backend takes none.
    /// Never waits. The default takes none.
    fn controller_look(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// Writes the record of the last looks ([`controller_look`](Self::controller_look)) to the
    /// system's log, with the registers the description marks to be read twice read twice now, a
    /// little apart, so a counter that runs (a frame number) shows whether it still runs. For a
    /// stall, once, never in the steady state: it may wait a millisecond. `Ok(true)` when a record
    /// was written, `Ok(false)` when the backend has none. The default writes none.
    fn controller_record(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// What the last [`enable`](Self::enable) met, in words: why it failed, when its error kind
    /// does not say it, or what the function it enabled lacks (a part of it the system refused,
    /// the rest up): a state of the system the function runs on that no retry clears (the
    /// backend's own text). `None` by default, and after an enable that met nothing.
    fn enable_note(&self) -> Option<&'static str> {
        None
    }
    /// Whether the last [`enable`](Self::enable) began work the backend finishes off the caller's
    /// thread (a privileged helper's answer, a bind the kernel takes its time over, a close that
    /// waits for the kernel) and said `Busy` for it: the caller asks again later with the same
    /// descriptors, and the call that finds the work done says how it went. Nothing is left
    /// behind that the caller must undo, and the caller must not take a pending enable as a
    /// failure: no [`disable`](Self::disable) in between (a `disable` undoes the work when it
    /// ends). [`enable_note`](Self::enable_note) says what it waits on. `false` by default: a
    /// backend whose enable never waits needs no change.
    fn enable_pending(&self) -> bool {
        false
    }
    /// Parks the live session (the bound gadget, its `ep0` and endpoint files) for the next
    /// function opened on the same controller, and lets go of the controller, so that function
    /// can be opened while this one still exists. Its [`enable`](Self::enable) with the same
    /// descriptors takes the session up without the gadget ever leaving the bus, so a holder's
    /// copies of the endpoints keep working. This function does nothing more after a park: its
    /// [`disable`](Self::disable) (and its drop) takes the parked session down only if nothing
    /// took it up. `true` when a live session was parked. `false` by default.
    fn park(&mut self) -> bool {
        false
    }
    /// What the last [`enable`](Self::enable) did with a parked session, if there was one.
    fn took_up(&self) -> Option<TookUp> {
        None
    }
    /// What happened since the last call, oldest first, or `None`. Never waits.
    ///
    /// A control request still pending when this is called is stalled by it: a function that
    /// reads on has not answered. An error of kind `Unavailable` means the controller let go
    /// of the function, as the trait's docs say.
    fn next_event(&mut self) -> Result<Option<UsbFunctionEvent>, Self::Error>;
    /// A descriptor that becomes readable when there may be something new for the caller: an
    /// event for [`next_event`](Self::next_event), the end of a data stage begun by
    /// [`control_in`](Self::control_in) or [`control_out`](Self::control_out), or a transfer of
    /// [`read`](Self::read) or [`write`](Self::write) that completed. A caller that waits on it
    /// in place of polling reads it (8 bytes, an eventfd's count) to clear each wake, then calls
    /// on as it would after a poll; a wake may find nothing. It is the same descriptor for the
    /// function's whole life, across `enable` and `disable`.
    ///
    /// A wake is never owed for what was there before the caller's last look: a caller looks
    /// once after it starts waiting. `None` by default: the caller polls.
    fn wait_handle(&self) -> Option<BufferHandle<'_>> {
        None
    }
    /// Answers the pending control request, which must be one whose data goes to the host
    /// ([`ControlSetup::is_in`]), with `data` as its data stage. At most the request's
    /// `length` bytes are sent, and fewer end the stage short. Returns how many were sent.
    ///
    /// `InvalidInput` when no request is pending, the pending one goes the other way, or a data
    /// stage is still under way; nothing changes. `Unavailable` when the host abandoned the
    /// request (a new request, a reset, a pull): nothing is pending afterwards. After `Ok` and
    /// after any other error nothing is pending either.
    ///
    /// Waits at most `timeout` for the host to take the data. A stage the host has not ended by
    /// then is not abandoned: it is `Timeout`, the stage goes on under way, and
    /// [`control_end`](Self::control_end) says how it ends. So a `timeout` of zero begins the
    /// stage and only looks, and a host that never ends a stage costs that one transfer and
    /// never a caller's wait. While a stage is under way [`next_event`](Self::next_event)
    /// reports nothing new: the host sends nothing more on endpoint 0 until it ends the stage,
    /// which it does within its own control timeout, by a new request, or by a reset.
    fn control_in(&mut self, data: &[u8], timeout: Duration) -> Result<usize, Self::Error>;
    /// Takes the data stage of the pending control request, which must be one whose data
    /// comes from the host, into `data`, and so accepts the request. `data` must hold the
    /// request's `length` bytes. A request with a `length` of 0 has no data stage and is
    /// accepted by this call with an empty `data`. Returns how many bytes came.
    ///
    /// Errors and what stays pending are as for [`control_in`](Self::control_in), and so is
    /// `timeout`: a stage the host has not ended by then is `Timeout` and goes on under way,
    /// and its bytes come with [`control_end`](Self::control_end).
    fn control_out(&mut self, data: &mut [u8], timeout: Duration) -> Result<usize, Self::Error>;
    /// How the data stage under way ended, without waiting: `None` while the host has not ended
    /// it, `Some(n)` once it has, with `n` the bytes sent or, for a request whose data comes from
    /// the host, the bytes taken into `data`. `data` must then hold the request's `length`,
    /// else `InvalidInput` and the bytes stay for the next call; for a request whose data goes
    /// to the host `data` is not used.
    ///
    /// `Unavailable` when the host abandoned the stage (a new request, a reset, a pull).
    /// `InvalidInput` when no stage is under way. After `Some` and after `Unavailable` nothing is
    /// under way. Disabling the function ends a stage under way with it.
    fn control_end(&mut self, data: &mut [u8]) -> Result<Option<usize>, Self::Error>;
    /// Refuses the pending control request with a protocol stall, which the host sees as
    /// "request not supported". Nothing is pending afterwards. `InvalidInput` when no request
    /// is pending (or its data stage is under way), `Unavailable` when the host had already
    /// abandoned it.
    fn control_stall(&mut self) -> Result<(), Self::Error>;
    /// Halts `endpoint` (`halted` true: it answers the host with a stall until the halt is
    /// cleared) or clears its halt and resets its data toggle (`halted` false). The host can
    /// clear a halt too, and the function is not told.
    ///
    /// `InvalidInput` for an endpoint the descriptors don't name, `Unsupported` for one that
    /// can't be halted (an isochronous endpoint), `Unavailable` while not configured.
    fn set_halt(&mut self, endpoint: u8, halted: bool) -> Result<(), Self::Error>;
    /// Takes what the host sent to the OUT endpoint `endpoint` (its address in the
    /// descriptors) into `data`, waiting at most `timeout`. Returns how many bytes came, which
    /// is 0 for a zero-length packet.
    ///
    /// `InvalidInput` for an endpoint the descriptors don't name or one of the other
    /// direction, `Timeout` when nothing came, `Unavailable` while not configured.
    ///
    /// A `Timeout` loses nothing: what the host sends later is there for the next `read`,
    /// whole. A `timeout` of zero only looks, so a caller that never waits reads this way. A
    /// transfer ends at a short packet, and `read` gives one transfer at a time: bytes of a
    /// transfer that did not fit `data` come with the next `read`, when `data` is a multiple
    /// of the endpoint's packet size. With any other size the bytes of a packet that did not
    /// fit may be dropped.
    fn read(
        &mut self,
        endpoint: u8,
        data: &mut [u8],
        timeout: Duration,
    ) -> Result<usize, Self::Error>;
    /// Hands `data` to the controller to send to the host on the IN endpoint `endpoint` (its
    /// address in the descriptors, bit 7 set) as one transfer, waiting at most `timeout` for
    /// the endpoint to be free of what was handed to it before. Returns how many bytes the
    /// controller took, which can be fewer than `data` holds: hand it the rest next, and it
    /// goes out as part of the same transfer when what was taken is a multiple of the
    /// endpoint's packet size (a controller takes no other short count). An empty `data`
    /// sends a zero-length packet.
    ///
    /// `Ok` says the bytes are the controller's, not that the host has them: the host takes
    /// them when it next asks, and a reset or a pull before that loses them, as it loses any
    /// transfer under way. `Timeout` when the endpoint stayed busy: nothing of `data` was
    /// taken, nothing already handed over is disturbed, and the call can be made again. A
    /// `timeout` of zero only looks. A transfer that failed after it was handed over is
    /// reported by the next `write` to the endpoint, which takes nothing. The other errors
    /// are as for [`read`](Self::read).
    fn write(&mut self, endpoint: u8, data: &[u8], timeout: Duration)
    -> Result<usize, Self::Error>;
    /// Borrows the function's two bulk endpoints as descriptors a process can read and write
    /// itself: `[OUT, IN]`, the OUT endpoint (the host's writes, read by the device) first. The
    /// descriptors block, as the controller's files do, and stay good while the function is
    /// enabled, through the host going away and coming back. Once the function is disabled
    /// they are dead for good, and a holder must give them up.
    ///
    /// `Unavailable` while not enabled, `Unsupported` for a function that doesn't have one bulk
    /// OUT and one bulk IN endpoint, or whose backend can't lend them. The borrow is one of
    /// [`BufferHandle`], which is the descriptor form every backend lends. Allocates nothing.
    fn endpoint_handles(&self) -> Result<[BufferHandle<'_>; 2], Self::Error>;
}
