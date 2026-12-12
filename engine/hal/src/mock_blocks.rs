//! Mocks of the traits in [`crate::blocks`]. Clones share state, so a test
//! keeps one to feed and inspect what the code under test did with another.

use core::time::Duration;

use super::alloc::collections::{BTreeMap, VecDeque};
use super::alloc::vec;
use super::alloc::vec::Vec;
use super::{Shared, with};
use crate::ErrorKind;
use crate::blocks::{
    BufferHandle, BufferKind, Clocks, ControlSetup, DmaBuffer, DmaBuffers, Interrupt,
    InterruptEvent, IsoPacket, NetCounters, Registers, Reset, StreamEndpoint, StreamFrame,
    StreamStart, TookUp, Uart, UartFormat, UsbDevice, UsbDeviceId, UsbDeviceInfo, UsbFunction,
    UsbFunctionEvent, UsbHost,
};
use crate::usb_descriptors::{self, UsbDescriptors, UsbEndpoint};

/// The descriptors behind a stream whose buffers have handles, one file per buffer.
#[cfg(all(feature = "std", unix))]
type Files = super::alloc::sync::Arc<[super::std::fs::File]>;

fn copy(from: &[u8], to: &mut [u8]) -> usize {
    let n = from.len().min(to.len());
    to[..n].copy_from_slice(&from[..n]);
    n
}

#[derive(Debug, Default)]
struct RegistersState {
    values: BTreeMap<usize, u32>,
    writes: Vec<(usize, u32)>,
    size: usize,
}

/// A register window that remembers its values and every write.
#[derive(Debug, Clone, Default)]
pub struct MockRegisters {
    state: Shared<RegistersState>,
}

impl MockRegisters {
    pub fn new(size: usize) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| s.size = size);
        mock
    }

    /// Sets a value as the hardware would, without recording a write.
    pub fn set(&self, offset: usize, value: u32) {
        with(&self.state, |s| {
            s.values.insert(offset, value);
        });
    }

    pub fn writes(&self) -> Vec<(usize, u32)> {
        with(&self.state, |s| s.writes.clone())
    }
}

impl Registers for MockRegisters {
    type Error = ErrorKind;

    fn size(&self) -> usize {
        with(&self.state, |s| s.size)
    }

    fn read32(&mut self, offset: usize) -> Result<u32, ErrorKind> {
        with(&self.state, |s| {
            if offset + 4 > s.size {
                return Err(ErrorKind::InvalidInput);
            }
            Ok(s.values.get(&offset).copied().unwrap_or(0))
        })
    }

    fn write32(&mut self, offset: usize, value: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if offset + 4 > s.size {
                return Err(ErrorKind::InvalidInput);
            }
            s.values.insert(offset, value);
            s.writes.push((offset, value));
            Ok(())
        })
    }
}

#[derive(Debug, Default)]
struct InterruptState {
    enabled: bool,
    pending: VecDeque<InterruptEvent>,
}

/// An interrupt line a test fires by hand. `wait` never blocks.
#[derive(Debug, Clone, Default)]
pub struct MockInterrupt {
    state: Shared<InterruptState>,
}

impl MockInterrupt {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn fire(&self, timestamp_ns: u64) {
        with(&self.state, |s| {
            if s.enabled {
                s.pending.push_back(InterruptEvent {
                    count: 1,
                    timestamp_ns,
                });
            }
        });
    }

    pub fn enabled(&self) -> bool {
        with(&self.state, |s| s.enabled)
    }
}

impl Interrupt for MockInterrupt {
    type Error = ErrorKind;

    fn enable(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.enabled = true);
        Ok(())
    }

    fn disable(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.enabled = false);
        Ok(())
    }

    fn wait(&mut self, _timeout: Option<Duration>) -> Result<Option<InterruptEvent>, ErrorKind> {
        Ok(with(&self.state, |s| s.pending.pop_front()))
    }
}

#[derive(Debug, Default)]
struct DmaState {
    next: u32,
    buffers: BTreeMap<u32, Vec<u8>>,
    owned_by_device: BTreeMap<u32, bool>,
    /// Each buffer's device address.
    addresses: BTreeMap<u32, u64>,
    /// Where the next buffer is, for memory made with [`MockDma::at`].
    address: Option<u64>,
}

/// DMA memory backed by the heap. A CPU access to a buffer the device holds
/// fails, so a missing sync shows up in a test.
#[derive(Debug, Clone, Default)]
pub struct MockDma {
    state: Shared<DmaState>,
}

impl MockDma {
    /// Memory whose buffer `n` is at device address `n << 32`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Memory whose buffers follow each other from device address `base`, each starting on a
    /// 4 KiB boundary, as a block below 4 GiB sees it.
    pub fn at(base: u64) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| s.address = Some(base));
        mock
    }

    /// Writes as the block would, whoever holds the buffer.
    pub fn device_write(&self, id: u32, offset: usize, data: &[u8]) {
        with(&self.state, |s| {
            if let Some(buffer) = s.buffers.get_mut(&id) {
                buffer[offset..offset + data.len()].copy_from_slice(data);
            }
        });
    }

    /// Reads as the block would, whoever holds the buffer. `None` when the range is not in it.
    pub fn device_read(&self, id: u32, offset: usize, out: &mut [u8]) -> Option<()> {
        with(&self.state, |s| {
            let buffer = s.buffers.get(&id)?;
            out.copy_from_slice(buffer.get(offset..offset.checked_add(out.len())?)?);
            Some(())
        })
    }

    /// The buffer holding `device_address`, and the address's offset in it, as a block that
    /// follows an address finds it.
    pub fn buffer_at(&self, device_address: u64) -> Option<(u32, usize)> {
        with(&self.state, |s| {
            s.addresses.iter().find_map(|(&id, &start)| {
                let len = s.buffers.get(&id)?.len() as u64;
                let offset = device_address.checked_sub(start)?;
                (offset < len).then_some((id, offset as usize))
            })
        })
    }

    /// Whether the block holds buffer `id`: it was last synced for the device.
    pub fn device_holds(&self, id: u32) -> bool {
        with(&self.state, |s| {
            s.owned_by_device.get(&id).copied().unwrap_or(false)
        })
    }

    pub fn live_buffers(&self) -> usize {
        with(&self.state, |s| s.buffers.len())
    }
}

impl DmaState {
    fn range(&mut self, id: u32, offset: u64, len: usize) -> Result<&mut [u8], ErrorKind> {
        if self.owned_by_device.get(&id).copied().unwrap_or(false) {
            return Err(ErrorKind::Busy);
        }
        let buffer = self.buffers.get_mut(&id).ok_or(ErrorKind::NotFound)?;
        let start = usize::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
        let end = start.checked_add(len).ok_or(ErrorKind::InvalidInput)?;
        buffer.get_mut(start..end).ok_or(ErrorKind::InvalidInput)
    }

    fn set_owner(&mut self, id: u32, device: bool) -> Result<(), ErrorKind> {
        if !self.buffers.contains_key(&id) {
            return Err(ErrorKind::NotFound);
        }
        self.owned_by_device.insert(id, device);
        Ok(())
    }
}

impl DmaBuffers for MockDma {
    type Error = ErrorKind;

    fn allocate(&mut self, len: u64) -> Result<DmaBuffer, ErrorKind> {
        with(&self.state, |s| {
            let size = usize::try_from(len).map_err(|_| ErrorKind::InvalidInput)?;
            s.next += 1;
            let id = s.next;
            s.buffers.insert(id, vec![0; size]);
            let device_address = match s.address {
                Some(at) => {
                    s.address = Some(at + len.next_multiple_of(0x1000));
                    at
                }
                None => u64::from(id) << 32,
            };
            s.addresses.insert(id, device_address);
            Ok(DmaBuffer {
                id,
                len,
                device_address,
            })
        })
    }

    fn release(&mut self, id: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.owned_by_device.remove(&id);
            s.addresses.remove(&id);
            s.buffers.remove(&id).map(|_| ()).ok_or(ErrorKind::NotFound)
        })
    }

    fn write(&mut self, id: u32, offset: u64, data: &[u8]) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.range(id, offset, data.len())?.copy_from_slice(data);
            Ok(())
        })
    }

    fn read(&mut self, id: u32, offset: u64, out: &mut [u8]) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            out.copy_from_slice(s.range(id, offset, out.len())?);
            Ok(())
        })
    }

    fn sync_for_device(&mut self, id: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.set_owner(id, true))
    }

    fn sync_for_cpu(&mut self, id: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.set_owner(id, false))
    }
}

#[derive(Debug, Default)]
struct ClocksState {
    enabled: BTreeMap<u32, bool>,
    rates: BTreeMap<u32, u64>,
    /// How many there are; `None` takes any index.
    count: Option<u32>,
}

impl ClocksState {
    fn has(&self, clock: u32) -> Result<(), ErrorKind> {
        match self.count {
            Some(count) if clock >= count => Err(ErrorKind::NotFound),
            _ => Ok(()),
        }
    }
}

/// Clocks that take any rate they are given.
#[derive(Debug, Clone, Default)]
pub struct MockClocks {
    state: Shared<ClocksState>,
}

impl MockClocks {
    /// Clocks at any index.
    pub fn new() -> Self {
        Self::default()
    }

    /// `count` clocks: an index past them is `NotFound`, as on a real block.
    pub fn counted(count: u32) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| s.count = Some(count));
        mock
    }

    pub fn enabled(&self, clock: u32) -> bool {
        with(&self.state, |s| {
            s.enabled.get(&clock).copied().unwrap_or(false)
        })
    }
}

impl Clocks for MockClocks {
    type Error = ErrorKind;

    fn enable(&mut self, clock: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.has(clock)?;
            s.enabled.insert(clock, true);
            Ok(())
        })
    }

    fn disable(&mut self, clock: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.has(clock)?;
            s.enabled.insert(clock, false);
            Ok(())
        })
    }

    fn rate_hz(&mut self, clock: u32) -> Result<u64, ErrorKind> {
        with(&self.state, |s| {
            s.has(clock)?;
            Ok(s.rates.get(&clock).copied().unwrap_or(0))
        })
    }

    fn set_rate_hz(&mut self, clock: u32, hz: u64) -> Result<u64, ErrorKind> {
        with(&self.state, |s| {
            s.has(clock)?;
            s.rates.insert(clock, hz);
            Ok(hz)
        })
    }
}

#[derive(Debug, Default)]
struct ResetState {
    history: Vec<(u32, bool)>,
    /// How many lines there are; `None` takes any index.
    count: Option<u32>,
}

impl ResetState {
    fn change(&mut self, line: u32, asserted: bool) -> Result<(), ErrorKind> {
        if self.count.is_some_and(|count| line >= count) {
            return Err(ErrorKind::NotFound);
        }
        self.history.push((line, asserted));
        Ok(())
    }
}

/// Reset lines that record each change as `(line, asserted)`.
#[derive(Debug, Clone, Default)]
pub struct MockReset {
    state: Shared<ResetState>,
}

impl MockReset {
    /// Lines at any index.
    pub fn new() -> Self {
        Self::default()
    }

    /// `count` lines: an index past them is `NotFound`, as on a real block.
    pub fn counted(count: u32) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| s.count = Some(count));
        mock
    }

    pub fn history(&self) -> Vec<(u32, bool)> {
        with(&self.state, |s| s.history.clone())
    }
}

impl Reset for MockReset {
    type Error = ErrorKind;

    fn assert(&mut self, line: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.change(line, true))
    }

    fn deassert(&mut self, line: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.change(line, false))
    }
}

/// What answers a [`MockUart`]'s writes: given the bytes written, the bytes that arrive back.
type Responder = super::alloc::boxed::Box<dyn FnMut(&[u8]) -> Vec<u8> + Send>;

#[derive(Default)]
struct UartState {
    format: Option<UartFormat>,
    incoming: VecDeque<u8>,
    sent: Vec<u8>,
    responder: Option<Responder>,
}

impl core::fmt::Debug for UartState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UartState")
            .field("format", &self.format)
            .field("incoming", &self.incoming)
            .field("sent", &self.sent)
            .field("responder", &self.responder.is_some())
            .finish()
    }
}

/// A serial port with a test at the far end.
#[derive(Debug, Clone, Default)]
pub struct MockUart {
    state: Shared<UartState>,
}

impl MockUart {
    pub fn new() -> Self {
        Self::default()
    }

    /// The rate last configured, 0 before any.
    pub fn baud(&self) -> u32 {
        with(&self.state, |s| s.format.map_or(0, |f| f.baud))
    }

    /// The format last configured.
    pub fn format(&self) -> Option<UartFormat> {
        with(&self.state, |s| s.format)
    }

    pub fn receive(&self, data: &[u8]) {
        with(&self.state, |s| s.incoming.extend(data.iter().copied()));
    }

    pub fn sent(&self) -> Vec<u8> {
        with(&self.state, |s| s.sent.clone())
    }

    /// Puts a device at the far end: from now on each write is handed to `respond`, and what it
    /// returns arrives to be read, as a device that answers requests would send it.
    pub fn respond_with(&self, respond: impl FnMut(&[u8]) -> Vec<u8> + Send + 'static) {
        with(&self.state, |s| {
            s.responder = Some(super::alloc::boxed::Box::new(respond))
        });
    }
}

impl Uart for MockUart {
    type Error = ErrorKind;

    fn configure(&mut self, format: UartFormat) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.format = Some(format));
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            s.sent.extend_from_slice(data);
            if let Some(respond) = s.responder.as_mut() {
                let reply = respond(data);
                s.incoming.extend(reply);
            }
        });
        Ok(data.len())
    }

    fn read(&mut self, out: &mut [u8], _timeout: Duration) -> Result<usize, ErrorKind> {
        Ok(with(&self.state, |s| {
            let n = out.len().min(s.incoming.len());
            for (slot, byte) in out.iter_mut().zip(s.incoming.drain(..n)) {
                *slot = byte;
            }
            n
        }))
    }
}

#[derive(Debug, Default)]
struct StreamState {
    buffers: u32,
    published: VecDeque<StreamFrame>,
    returned: VecDeque<u32>,
    jobs: VecDeque<Vec<u8>>,
    /// What each buffer holds, and whether the producer has it. A buffer with a handle keeps
    /// its bytes behind the handle, and only its length here.
    contents: Vec<Vec<u8>>,
    held: Vec<bool>,
    /// The consumer's holds per buffer: a frame taken from `take_frame` holds its buffer until the
    /// consumer returns it. The buffer goes back to the producer only when no hold is left, as a
    /// reader's marks keep a buffer from reuse in the shared ring.
    consumer: Vec<u32>,
    /// Held since before the consumer changed: nothing is behind it until it is taken again.
    stale: Vec<bool>,
    /// Times the producer faulted its consumer.
    faults: u32,
    /// Job ends the producer published: identity, reason and end time, in order.
    job_ends: VecDeque<(u64, u32, u64)>,
    /// Frame starts the producer announced, in order.
    starts: VecDeque<StreamStart>,
    /// Whether the test's consumer rings the job bell when it posts.
    jobs_ring: bool,
    /// No consumer is attached ([`MockStream::set_attached`]).
    detached: bool,
}

/// A stream with a test playing the consumer.
#[derive(Debug, Clone, Default)]
pub struct MockStream {
    state: Shared<StreamState>,
    /// Set when the buffers have handles. Fixed when the stream is made, so a handle can be
    /// lent for as long as the stream is borrowed.
    #[cfg(all(feature = "std", unix))]
    files: Option<Files>,
}

impl MockStream {
    /// Starts with every buffer free. The buffers hold no bytes, so nothing can be written.
    pub fn new(buffers: u32) -> Self {
        Self::with_bytes(buffers, 0)
    }

    /// Starts with every buffer free and `buffer_bytes` long, for a producer that writes them.
    pub fn with_bytes(buffers: u32, buffer_bytes: usize) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| {
            s.buffers = buffers;
            s.returned.extend(0..buffers);
            s.contents = vec![vec![0; buffer_bytes]; buffers as usize];
            s.held = vec![false; buffers as usize];
            s.stale = vec![false; buffers as usize];
            s.consumer = vec![0; buffers as usize];
        });
        mock
    }

    /// Starts with every buffer free and behind a handle, as a stream of dma-bufs is: one
    /// descriptor per buffer, each as long as its file. `write`, `read`, [`fill`](Self::fill)
    /// and [`contents`](Self::contents) go to the same memory the handle names, by `pread` and
    /// `pwrite`. A sealed memfd stands in for a dma-buf, which takes neither call.
    #[cfg(all(feature = "std", unix))]
    pub fn with_handles(buffers: Vec<super::std::os::fd::OwnedFd>) -> Self {
        let files: Files = buffers
            .into_iter()
            .map(super::std::fs::File::from)
            .collect();
        let lengths = files.iter().map(|file| {
            let bytes = file.metadata().map_or(0, |m| m.len());
            usize::try_from(bytes).unwrap_or(usize::MAX)
        });
        let mut mock = Self::default();
        with(&mock.state, |s| {
            s.buffers = files.len() as u32;
            s.returned.extend(0..s.buffers);
            s.contents = lengths.map(|bytes| vec![0; bytes]).collect();
            s.held = vec![false; files.len()];
            s.stale = vec![false; files.len()];
            s.consumer = vec![0; files.len()];
        });
        mock.files = Some(files);
        mock
    }

    /// The file behind `buffer`, when the buffers have handles.
    #[cfg(all(feature = "std", unix))]
    fn file(&self, buffer: u32) -> Option<&super::std::fs::File> {
        self.files.as_ref()?.get(buffer as usize)
    }

    /// Copies `data` to `offset` of the memory behind `buffer`'s handle. `None` when the buffer
    /// has no handle, so its bytes are the ones kept here.
    #[cfg(all(feature = "std", unix))]
    fn store(&self, buffer: u32, offset: usize, data: &[u8]) -> Option<Result<(), ErrorKind>> {
        use super::std::os::unix::fs::FileExt;
        let file = self.file(buffer)?;
        Some(
            file.write_all_at(data, offset as u64)
                .map_err(|_| ErrorKind::Failed),
        )
    }

    #[cfg(not(all(feature = "std", unix)))]
    fn store(&self, _: u32, _: usize, _: &[u8]) -> Option<Result<(), ErrorKind>> {
        None
    }

    /// Copies from `offset` of the memory behind `buffer`'s handle into `out`. `None` when the
    /// buffer has no handle.
    #[cfg(all(feature = "std", unix))]
    fn load(&self, buffer: u32, offset: usize, out: &mut [u8]) -> Option<Result<(), ErrorKind>> {
        use super::std::os::unix::fs::FileExt;
        let file = self.file(buffer)?;
        Some(
            file.read_exact_at(out, offset as u64)
                .map_err(|_| ErrorKind::Failed),
        )
    }

    #[cfg(not(all(feature = "std", unix)))]
    fn load(&self, _: u32, _: usize, _: &mut [u8]) -> Option<Result<(), ErrorKind>> {
        None
    }

    /// The consumer goes and another takes its place, on memory of its own. Whatever the
    /// consumer had comes back free and its jobs are forgotten. A buffer the producer holds
    /// stays held with nothing behind it: it has no handle, and publishing it reaches no one
    /// and frees it.
    pub fn change_consumer(&self) {
        with(&self.state, |s| {
            s.published.clear();
            s.jobs.clear();
            s.consumer.iter_mut().for_each(|c| *c = 0);
            for buffer in 0..s.buffers {
                let held = s.held.get(buffer as usize) == Some(&true);
                if let Some(stale) = s.stale.get_mut(buffer as usize) {
                    *stale = held;
                }
                if !held && !s.returned.contains(&buffer) {
                    s.returned.push_back(buffer);
                }
            }
        });
    }

    /// How many times the producer has faulted its consumer.
    pub fn faults(&self) -> u32 {
        with(&self.state, |s| s.faults)
    }

    /// Puts `data` at the start of `buffer`, as a consumer handing the producer input would.
    /// Nothing happens when it doesn't fit.
    pub fn fill(&self, buffer: u32, data: &[u8]) {
        let fits = with(&self.state, |s| {
            let to = s.contents.get_mut(buffer as usize);
            to.and_then(|to| to.get_mut(..data.len()))
                .map(|to| to.copy_from_slice(data))
                .is_some()
        });
        if fits {
            let _ = self.store(buffer, 0, data);
        }
    }

    /// What `buffer` holds now.
    pub fn contents(&self, buffer: u32) -> Vec<u8> {
        let mut contents = with(&self.state, |s| {
            s.contents.get(buffer as usize).cloned().unwrap_or_default()
        });
        let _ = self.load(buffer, 0, &mut contents);
        contents
    }

    /// The next published frame. Taking it holds its buffer until [`return_buffer`](Self::return_buffer).
    pub fn take_frame(&self) -> Option<StreamFrame> {
        with(&self.state, |s| {
            let frame = s.published.pop_front()?;
            if let Some(c) = s.consumer.get_mut(frame.buffer as usize) {
                *c += 1;
            }
            Some(frame)
        })
    }

    /// The next job end the producer published, as (identity, reason, end time).
    pub fn take_job_end(&self) -> Option<(u64, u32, u64)> {
        with(&self.state, |s| s.job_ends.pop_front())
    }

    /// The next frame start the producer announced ([`StreamEndpoint::publish_start`]).
    pub fn take_start(&self) -> Option<StreamStart> {
        with(&self.state, |s| s.starts.pop_front())
    }

    /// Lets go of one hold on `buffer`: a consumer's (a frame taken with `take_frame`), or the
    /// producer's own (a buffer taken with `next_buffer` and given back unpublished, as the shared
    /// ring's writer reclaims one). The buffer goes back to the producer when its last hold is let
    /// go. `InvalidInput` when neither holds it: a double release, or a buffer never taken, as the
    /// shared ring refuses.
    pub fn return_buffer(&self, buffer: u32) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if let Some(count) = s.consumer.get_mut(buffer as usize).filter(|c| **c > 0) {
                *count -= 1;
                if *count == 0 {
                    s.returned.push_back(buffer);
                }
                return Ok(());
            }
            match s.held.get_mut(buffer as usize) {
                Some(held) if *held => {
                    *held = false;
                    s.returned.push_back(buffer);
                    Ok(())
                }
                _ => Err(ErrorKind::InvalidInput),
            }
        })
    }

    pub fn post_job(&self, job: &[u8]) {
        with(&self.state, |s| s.jobs.push_back(job.to_vec()));
    }

    /// Says the consumer rings the job bell when it posts ([`StreamEndpoint::jobs_wake`]). The
    /// mock rings nothing: the test plays the wake by ticking the producer.
    pub fn set_jobs_ring(&self, rings: bool) {
        with(&self.state, |s| s.jobs_ring = rings);
    }

    /// Says whether a consumer is attached, for [`StreamEndpoint::jobs_wake`] only: with none,
    /// a post cannot come and an attach would kick the producer. Attached by default.
    pub fn set_attached(&self, attached: bool) {
        with(&self.state, |s| s.detached = !attached);
    }
}

impl StreamEndpoint for MockStream {
    type Error = ErrorKind;

    fn buffer_count(&self) -> u32 {
        with(&self.state, |s| s.buffers)
    }

    fn buffer_kind(&self) -> BufferKind {
        #[cfg(all(feature = "std", unix))]
        if self.files.is_some() {
            return BufferKind::Handles;
        }
        BufferKind::Plain
    }

    fn publish_job_end(
        &mut self,
        identity: u64,
        reason: u32,
        end_ns: u64,
    ) -> Result<(), ErrorKind> {
        if reason == 0 {
            return Err(ErrorKind::InvalidInput);
        }
        with(&self.state, |s| {
            s.job_ends.push_back((identity, reason, end_ns))
        });
        Ok(())
    }

    fn publish_start(&mut self, start: StreamStart) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if start.buffer >= s.buffers {
                return Err(ErrorKind::InvalidInput);
            }
            s.starts.push_back(start);
            Ok(())
        })
    }

    fn publish(&mut self, frame: StreamFrame) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if frame.buffer >= s.buffers {
                return Err(ErrorKind::InvalidInput);
            }
            s.held[frame.buffer as usize] = false;
            if core::mem::take(&mut s.stale[frame.buffer as usize]) {
                // Taken under a consumer that has gone: it reaches no one and is free again.
                s.returned.push_back(frame.buffer);
            } else {
                s.published.push_back(frame);
            }
            Ok(())
        })
    }

    fn next_buffer(&mut self) -> Result<Option<u32>, ErrorKind> {
        Ok(with(&self.state, |s| {
            let buffer = s.returned.pop_front()?;
            if let Some(held) = s.held.get_mut(buffer as usize) {
                *held = true;
            }
            if let Some(stale) = s.stale.get_mut(buffer as usize) {
                *stale = false;
            }
            Some(buffer)
        }))
    }

    fn jobs_wake(&self) -> bool {
        with(&self.state, |s| s.detached || s.jobs_ring)
    }

    fn next_job(&mut self, out: &mut [u8]) -> Result<Option<usize>, ErrorKind> {
        with(&self.state, |s| match s.jobs.front() {
            None => Ok(None),
            Some(job) if job.len() > out.len() => Err(ErrorKind::InvalidInput),
            Some(job) => {
                let n = copy(job, out);
                s.jobs.pop_front();
                Ok(Some(n))
            }
        })
    }

    fn write(&mut self, buffer: u32, offset: usize, data: &[u8]) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.held.get(buffer as usize) != Some(&true) {
                return Err(ErrorKind::InvalidInput);
            }
            let end = offset.checked_add(data.len());
            let range = end.and_then(|end| s.contents[buffer as usize].get_mut(offset..end));
            range.ok_or(ErrorKind::InvalidInput)?.copy_from_slice(data);
            Ok(true)
        })?;
        self.store(buffer, offset, data).transpose()?;
        Ok(true)
    }

    fn read(&mut self, buffer: u32, offset: usize, out: &mut [u8]) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.held.get(buffer as usize) != Some(&true) {
                return Err(ErrorKind::InvalidInput);
            }
            let end = offset.checked_add(out.len());
            let range = end.and_then(|end| s.contents[buffer as usize].get(offset..end));
            out.copy_from_slice(range.ok_or(ErrorKind::InvalidInput)?);
            Ok(true)
        })?;
        self.load(buffer, offset, out).transpose()?;
        Ok(true)
    }

    fn buffer_handle(&self, buffer: u32) -> Result<Option<BufferHandle<'_>>, ErrorKind> {
        let stale = with(&self.state, |s| {
            if s.held.get(buffer as usize) != Some(&true) {
                return Err(ErrorKind::InvalidInput);
            }
            Ok(s.stale.get(buffer as usize) == Some(&true))
        })?;
        #[cfg(all(feature = "std", unix))]
        if let Some(file) = self.file(buffer) {
            use super::std::os::fd::AsFd;
            return Ok((!stale).then(|| BufferHandle::from(file.as_fd())));
        }
        let _ = stale;
        Err(ErrorKind::Unsupported)
    }

    /// The faulted consumer is gone and the test plays the next one, as
    /// [`change_consumer`](Self::change_consumer) does.
    fn buffer_current(&self, buffer: u32) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.held.get(buffer as usize) != Some(&true) {
                return Err(ErrorKind::InvalidInput);
            }
            Ok(s.stale.get(buffer as usize) != Some(&true))
        })
    }

    fn fault_consumer(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.faults += 1);
        self.change_consumer();
        Ok(())
    }
}

#[derive(Debug, Default)]
struct UsbDeviceState {
    descriptor: Vec<u8>,
    claimed: Vec<u8>,
    alternates: BTreeMap<u8, u8>,
    in_data: VecDeque<Vec<u8>>,
    iso: VecDeque<Vec<u8>>,
    /// The isochronous stream started: endpoint, transfers, packets, packet bytes.
    iso_stream: Option<(u8, u8, u16, u32)>,
    /// Transfers handed over by `iso_in_next`.
    iso_taken: u64,
    written: Vec<(u8, Vec<u8>)>,
    controls: Vec<ControlSetup>,
    /// Interfaces a kernel driver holds.
    kernel_drivers: Vec<u8>,
    /// Every `detach_kernel_driver`, by interface.
    detaches: Vec<u8>,
    /// Resets asked for, whether or not they were carried out.
    resets: u32,
    reset_reenumerates: bool,
    reset_errors: VecDeque<ErrorKind>,
    /// The device this handle opened has left.
    gone: bool,
}

/// A USB device a test feeds. A read with nothing queued times out. Once it has left (see
/// [`reset_reenumerates`](Self::reset_reenumerates) and [`unplug`](Self::unplug)), every call
/// fails with `Unavailable`.
#[derive(Debug, Clone, Default)]
pub struct MockUsbDevice {
    state: Shared<UsbDeviceState>,
}

impl MockUsbDevice {
    pub fn new(descriptor: &[u8]) -> Self {
        let mock = Self::default();
        with(&mock.state, |s| s.descriptor = descriptor.to_vec());
        mock
    }

    pub fn queue_in(&self, data: &[u8]) {
        with(&self.state, |s| s.in_data.push_back(data.to_vec()));
    }

    /// Queues one packet for the next isochronous transfers.
    pub fn queue_iso(&self, packet: &[u8]) {
        with(&self.state, |s| s.iso.push_back(packet.to_vec()));
    }

    /// The isochronous stream started, as `(endpoint, transfers, packets, packet_bytes)`.
    pub fn iso_stream(&self) -> Option<(u8, u8, u16, u32)> {
        with(&self.state, |s| s.iso_stream)
    }

    /// How many transfers `iso_in_next` has handed over.
    pub fn iso_taken(&self) -> u64 {
        with(&self.state, |s| s.iso_taken)
    }

    pub fn written(&self) -> Vec<(u8, Vec<u8>)> {
        with(&self.state, |s| s.written.clone())
    }

    pub fn controls(&self) -> Vec<ControlSetup> {
        with(&self.state, |s| s.controls.clone())
    }

    pub fn claimed(&self) -> Vec<u8> {
        with(&self.state, |s| s.claimed.clone())
    }

    pub fn alternate(&self, interface: u8) -> Option<u8> {
        with(&self.state, |s| s.alternates.get(&interface).copied())
    }

    /// Binds a kernel driver to `interface`: a claim finds it `Busy` until it is detached.
    pub fn bind_kernel_driver(&self, interface: u8) {
        with(&self.state, |s| {
            if !s.kernel_drivers.contains(&interface) {
                s.kernel_drivers.push(interface);
            }
        });
    }

    /// Whether a kernel driver holds `interface`.
    pub fn kernel_driver_bound(&self, interface: u8) -> bool {
        with(&self.state, |s| s.kernel_drivers.contains(&interface))
    }

    /// Every `detach_kernel_driver` so far, by interface, in order.
    pub fn detaches(&self) -> Vec<u8> {
        with(&self.state, |s| s.detaches.clone())
    }

    /// How many times `reset` was called, whatever it returned.
    pub fn resets(&self) -> u32 {
        with(&self.state, |s| s.resets)
    }

    /// Whether a reset makes the device come back as a different one, as a firmware load does:
    /// the reset then returns `Unavailable` and the handle is dead.
    pub fn reset_reenumerates(&self, reenumerates: bool) {
        with(&self.state, |s| s.reset_reenumerates = reenumerates);
    }

    /// The next reset fails with `error` and is not carried out. Queued errors go in order.
    pub fn fail_next_reset(&self, error: ErrorKind) {
        with(&self.state, |s| s.reset_errors.push_back(error));
    }

    /// The device leaves the bus: every call on the handle fails with `Unavailable` from now on.
    pub fn unplug(&self) {
        with(&self.state, |s| s.gone = true);
    }

    /// Whether the device this handle opened has left.
    pub fn is_gone(&self) -> bool {
        with(&self.state, |s| s.gone)
    }

    fn present(&self) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if s.gone {
                Err(ErrorKind::Unavailable)
            } else {
                Ok(())
            }
        })
    }

    fn pop_in(&self, data: &mut [u8]) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            let next = s.in_data.pop_front().ok_or(ErrorKind::Timeout)?;
            Ok(copy(&next, data))
        })
    }

    fn record_out(&self, endpoint: u8, data: &[u8]) -> usize {
        with(&self.state, |s| s.written.push((endpoint, data.to_vec())));
        data.len()
    }
}

impl UsbDevice for MockUsbDevice {
    type Error = ErrorKind;

    fn config_descriptor(&mut self, _index: u8, out: &mut [u8]) -> Result<usize, ErrorKind> {
        self.present()?;
        Ok(with(&self.state, |s| copy(&s.descriptor, out)))
    }

    /// Claims stand across a reset that keeps the device, and alternate settings go back to
    /// none, the stricter of what hosts do.
    fn reset(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.resets += 1;
            if s.gone {
                return Err(ErrorKind::Unavailable);
            }
            if let Some(error) = s.reset_errors.pop_front() {
                return Err(error);
            }
            s.alternates.clear();
            if s.reset_reenumerates {
                s.gone = true;
                return Err(ErrorKind::Unavailable);
            }
            Ok(())
        })
    }

    fn detach_kernel_driver(&mut self, interface: u8) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if s.gone {
                return Err(ErrorKind::Unavailable);
            }
            s.detaches.push(interface);
            s.kernel_drivers.retain(|i| *i != interface);
            Ok(())
        })
    }

    fn claim_interface(&mut self, interface: u8) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if s.gone {
                return Err(ErrorKind::Unavailable);
            }
            if s.claimed.contains(&interface) || s.kernel_drivers.contains(&interface) {
                return Err(ErrorKind::Busy);
            }
            s.claimed.push(interface);
            Ok(())
        })
    }

    fn release_interface(&mut self, interface: u8) -> Result<(), ErrorKind> {
        self.present()?;
        with(&self.state, |s| s.claimed.retain(|i| *i != interface));
        Ok(())
    }

    fn set_alternate(&mut self, interface: u8, alternate: u8) -> Result<(), ErrorKind> {
        self.present()?;
        with(&self.state, |s| s.alternates.insert(interface, alternate));
        Ok(())
    }

    fn control_in(
        &mut self,
        setup: ControlSetup,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.present()?;
        with(&self.state, |s| s.controls.push(setup));
        self.pop_in(data)
    }

    fn control_out(
        &mut self,
        setup: ControlSetup,
        data: &[u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.present()?;
        with(&self.state, |s| s.controls.push(setup));
        Ok(self.record_out(0, data))
    }

    fn bulk_in(
        &mut self,
        _endpoint: u8,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.present()?;
        self.pop_in(data)
    }

    fn bulk_out(
        &mut self,
        endpoint: u8,
        data: &[u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.present()?;
        Ok(self.record_out(endpoint, data))
    }

    fn interrupt_in(
        &mut self,
        _endpoint: u8,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        self.present()?;
        self.pop_in(data)
    }

    fn iso_in_start(
        &mut self,
        endpoint: u8,
        transfers: u8,
        packets: u16,
        packet_bytes: u32,
    ) -> Result<(), ErrorKind> {
        self.present()?;
        if !crate::blocks::iso_shape_ok(transfers, packets, packet_bytes) {
            return Err(ErrorKind::InvalidInput);
        }
        with(&self.state, |s| {
            if s.iso_stream.is_some() {
                return Err(ErrorKind::Busy);
            }
            s.iso_stream = Some((endpoint, transfers, packets, packet_bytes));
            Ok(())
        })
    }

    /// Each transfer takes as many queued packets as it has; a packet with nothing queued
    /// for it comes empty and not intact.
    fn iso_in_next(
        &mut self,
        data: &mut [u8],
        packets: &mut [IsoPacket],
        _timeout: Duration,
    ) -> Result<(), ErrorKind> {
        self.present()?;
        with(&self.state, |s| {
            let (_, _, count, bytes) = s.iso_stream.ok_or(ErrorKind::InvalidInput)?;
            let room = usize::from(count) * bytes as usize;
            if packets.len() != usize::from(count) || data.len() < room {
                return Err(ErrorKind::InvalidInput);
            }
            for (packet, slot) in packets.iter_mut().zip(data.chunks_mut(bytes as usize)) {
                packet.capacity = bytes;
                match s.iso.pop_front() {
                    Some(sent) => {
                        packet.received = copy(&sent, slot) as u32;
                        packet.ok = true;
                    }
                    None => {
                        packet.received = 0;
                        packet.ok = false;
                    }
                }
            }
            s.iso_taken += 1;
            Ok(())
        })
    }

    fn iso_in_stop(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| s.iso_stream = None);
        Ok(())
    }
}

/// A USB host with devices a test plugs in.
#[derive(Debug, Clone, Default)]
pub struct MockUsbHost {
    state: Shared<Vec<(UsbDeviceInfo, MockUsbDevice)>>,
}

impl MockUsbHost {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn plug(&self, info: UsbDeviceInfo, device: MockUsbDevice) {
        with(&self.state, |s| s.push((info, device)));
    }

    pub fn unplug(&self, id: UsbDeviceId) {
        with(&self.state, |s| s.retain(|(info, _)| info.id != id));
    }
}

impl UsbHost for MockUsbHost {
    type Error = ErrorKind;
    type Device = MockUsbDevice;

    fn enumerate(&mut self, out: &mut [UsbDeviceInfo]) -> Result<usize, ErrorKind> {
        Ok(with(&self.state, |s| {
            for (slot, (info, _)) in out.iter_mut().zip(s.iter()) {
                *slot = *info;
            }
            s.len()
        }))
    }

    fn open(&mut self, id: UsbDeviceId) -> Result<MockUsbDevice, ErrorKind> {
        with(&self.state, |s| {
            s.iter()
                .find(|(info, _)| info.id == id)
                .map(|(_, device)| device.clone())
                .ok_or(ErrorKind::NotFound)
        })
    }
}

/// How a [`MockUsbFunction`] dealt with a control request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlAnswer {
    /// The data stage it sent.
    In(Vec<u8>),
    /// It took the host's data stage.
    Out,
    Stalled,
}

#[derive(Debug, Default)]
struct UsbFunctionState {
    descriptors: Option<Vec<u8>>,
    configured: bool,
    suspended: bool,
    /// The number of the park whose session waits to be taken up ([`UsbFunction::park`]).
    parked: Option<u32>,
    parks: u32,
    /// Parked sessions taken down because nothing took them up.
    parked_dropped: u32,
    took_up: Option<TookUp>,
    /// The next `next_event` takes this long first: a driver's call that overruns its deadline.
    stall_next: Option<Duration>,
    /// The controller let go: `next_event` fails until the function is enabled again.
    released: bool,
    refuse_enable: Option<ErrorKind>,
    /// How many more `enable` calls answer `Busy` as still under way.
    pending_enables: u32,
    /// What [`UsbFunction::enable_pending`] says: the last `enable` was answered as under way.
    enable_pending: bool,
    /// How many times `disable` has been called.
    disables: u32,
    /// How many times `restart` has been called.
    restarts: u32,
    /// What [`UsbFunction::enable_note`] says.
    enable_note: Option<&'static str>,
    /// The NCM interface's name the function reports once enabled.
    interface: Option<Vec<u8>>,
    serial_string: Option<bool>,
    /// The network interface's counts ([`UsbFunction::net_counters`]), `None` for no interface.
    net: Option<NetCounters>,
    /// Whether a probe can be sent ([`UsbFunction::net_probe`]).
    probe_sends: bool,
    /// Probes sent.
    probes: u32,
    /// The IN path is wedged: a probe is handed over and never completes, so the transmit count
    /// stands still. `heal` clears it at the next `enable`.
    wedged: bool,
    heal: bool,
    /// What [`UsbFunction::controller_interrupts`] reports.
    interrupts: Option<u64>,
    /// Whether [`UsbFunction::controller_look`] takes looks, and how many it took.
    looks_taken: bool,
    looks: u32,
    /// For each record [`UsbFunction::controller_record`] wrote, the looks taken by then.
    records: Vec<u32>,
    enables: u32,
    events: VecDeque<(UsbFunctionEvent, Vec<u8>)>,
    /// The request being answered, its `wLength`, and the data stage the host sends with it.
    pending: Option<(ControlSetup, u16, Vec<u8>)>,
    answers: Vec<(ControlSetup, ControlAnswer)>,
    halted: Vec<u8>,
    /// IN endpoints still busy with what they were handed before: a `write` times out.
    busy: Vec<u8>,
    from_host: VecDeque<(u8, Vec<u8>)>,
    to_host: Vec<(u8, Vec<u8>)>,
    /// The host ends no data stage until the test says so ([`MockUsbFunction::hold_stages`]).
    holds_stages: bool,
    /// The data stage under way, as `control_end` will report it.
    stage: Option<Stage>,
}

/// A data stage the host has not ended yet.
#[derive(Debug)]
struct Stage {
    setup: ControlSetup,
    answer: ControlAnswer,
    /// The bytes sent, or the host's data stage for a request whose data comes from it.
    sent: usize,
    from_host: Vec<u8>,
    /// How the host ended it, once it has.
    ended: Option<Result<(), ErrorKind>>,
}

impl UsbFunctionState {
    fn take_down(&mut self) {
        self.descriptors = None;
        self.configured = false;
        self.suspended = false;
        self.pending = None;
        self.stage = None;
        self.halted.clear();
        self.events.clear();
    }

    fn named(&self, endpoint: u8) -> Option<UsbEndpoint> {
        let set = UsbDescriptors::parse(self.descriptors.as_deref()?).ok()?;
        usb_descriptors::endpoints(set.full_speed()).find(|e| e.address == endpoint)
    }

    /// The bytes per service interval of an isochronous `endpoint`: the larger of its two
    /// speeds'. `None` for any other endpoint.
    fn iso_bytes(&self, endpoint: u8) -> Option<u32> {
        let set = UsbDescriptors::parse(self.descriptors.as_deref()?).ok()?;
        usb_descriptors::endpoints(set.full_speed())
            .chain(usb_descriptors::endpoints(set.high_speed().unwrap_or(&[])))
            .filter(|e| e.address == endpoint && e.attributes & 3 == 1)
            .map(|e| crate::blocks::iso_interval_bytes(e.max_packet))
            .max()
    }

    /// The endpoint, if the function is in a state to use it.
    fn usable(&self, endpoint: u8) -> Result<UsbEndpoint, ErrorKind> {
        if self.descriptors.is_none() {
            return Err(ErrorKind::Unavailable);
        }
        let named = self.named(endpoint).ok_or(ErrorKind::InvalidInput)?;
        if !self.configured {
            return Err(ErrorKind::Unavailable);
        }
        Ok(named)
    }

    fn answer(&mut self, answer: ControlAnswer) {
        if let Some((setup, _, _)) = self.pending.take() {
            self.answers.push((setup, answer));
        }
    }

    /// The answer to the pending request, as a stage: ended at once, or under way while the
    /// host holds stages (`Timeout`, as a backend whose host has not taken the data says).
    fn stage(&mut self, answer: ControlAnswer, sent: usize) -> Result<usize, ErrorKind> {
        if !self.holds_stages {
            self.answer(answer);
            return Ok(sent);
        }
        let Some((setup, _, from_host)) = self.pending.take() else {
            return Err(ErrorKind::InvalidInput);
        };
        self.stage = Some(Stage {
            setup,
            answer,
            sent,
            from_host,
            ended: None,
        });
        Err(ErrorKind::Timeout)
    }

    /// The `wLength` of the pending request, if it is one whose data goes to the host
    /// (`to_host`) or from it.
    fn pending(&self, to_host: bool) -> Result<u16, ErrorKind> {
        if self.descriptors.is_none() {
            return Err(ErrorKind::Unavailable);
        }
        match &self.pending {
            Some((setup, length, _)) if setup.is_in() == to_host => Ok(*length),
            _ => Err(ErrorKind::InvalidInput),
        }
    }
}

/// This board as a USB device, with a test playing the host. It keeps to what
/// [`UsbFunction`] says of states, pending requests and halts, and checks the descriptors.
#[derive(Debug, Clone, Default)]
pub struct MockUsbFunction {
    state: Shared<UsbFunctionState>,
    /// What [`UsbFunction::endpoint_handles`] lends: the OUT endpoint's file, then the IN's.
    /// Outside the state, so a borrow of it can outlive the lock.
    #[cfg(all(feature = "std", unix))]
    endpoint_files: Option<super::std::sync::Arc<[super::std::os::fd::OwnedFd; 2]>>,
    /// What [`UsbFunction::wait_handle`] gives. The mock never writes it: a test rings it, or
    /// leaves it unrung to play a lost wake.
    #[cfg(all(feature = "std", unix))]
    wait_file: Option<super::std::sync::Arc<super::std::os::fd::OwnedFd>>,
    /// The park this handle made, if it parked the session (see [`UsbFunction::park`]).
    parked_here: Option<u32>,
}

impl MockUsbFunction {
    pub fn new() -> Self {
        Self::default()
    }

    /// A function that lends `out` and `input` as its bulk endpoints: the OUT endpoint's file
    /// first, as [`UsbFunction::endpoint_handles`] orders them. A test plays the other end of
    /// each.
    #[cfg(all(feature = "std", unix))]
    pub fn with_endpoint_files(
        out: super::std::os::fd::OwnedFd,
        input: super::std::os::fd::OwnedFd,
    ) -> Self {
        Self {
            endpoint_files: Some(super::std::sync::Arc::new([out, input])),
            ..Self::default()
        }
    }

    /// The same function, giving `file` as its [`UsbFunction::wait_handle`].
    #[cfg(all(feature = "std", unix))]
    #[must_use]
    pub fn with_wait_file(mut self, file: super::std::os::fd::OwnedFd) -> Self {
        self.wait_file = Some(super::std::sync::Arc::new(file));
        self
    }

    /// The network interface name the function reports once it is enabled, as the kernel gives
    /// it; `None` for a function with no NCM function.
    pub fn set_interface_name(&self, name: Option<&str>) {
        with(&self.state, |s| {
            s.interface = name.map(|name| name.as_bytes().to_vec())
        });
    }

    /// The network interface's counts the function reports while enabled (`None`: no interface),
    /// and whether a probe can be sent on it. A probe sent while not wedged completes at once and
    /// counts one packet sent.
    pub fn set_net(&self, net: Option<NetCounters>, probe_sends: bool) {
        with(&self.state, |s| {
            s.net = net;
            s.probe_sends = probe_sends;
        });
    }

    /// Moves the network counts by what the host and the board sent meanwhile.
    pub fn net_traffic(&self, tx: u64, rx: u64) {
        with(&self.state, |s| {
            if let Some(net) = s.net.as_mut() {
                net.tx_packets += tx;
                net.rx_packets += rx;
            }
        });
    }

    /// Wedges the IN path, as a controller that stops completing IN transfers with nothing said:
    /// probes go in and the transmit count stands still. With `heal`, the next `enable` clears it,
    /// as a rebind does on the board.
    pub fn wedge_in(&self, wedged: bool, heal: bool) {
        with(&self.state, |s| {
            s.wedged = wedged;
            s.heal = heal;
        });
    }

    /// Probes sent so far.
    pub fn probes(&self) -> u32 {
        with(&self.state, |s| s.probes)
    }

    /// What `controller_interrupts` says.
    pub fn set_controller_interrupts(&self, interrupts: Option<u64>) {
        with(&self.state, |s| s.interrupts = interrupts);
    }

    /// Whether `controller_look` takes looks (it takes none until this says so).
    pub fn set_controller_looks(&self, taken: bool) {
        with(&self.state, |s| s.looks_taken = taken);
    }

    /// The looks `controller_look` has taken so far.
    pub fn controller_looks(&self) -> u32 {
        with(&self.state, |s| s.looks)
    }

    /// The records `controller_record` wrote: for each, how many looks had been taken by then.
    pub fn controller_records(&self) -> Vec<u32> {
        with(&self.state, |s| s.records.clone())
    }

    /// Whether the function reports a USB serial string once it is enabled (`None`: it cannot
    /// say). Read at each `serial_string_set`, so a test changes it between enables.
    pub fn set_serial_string(&self, set: Option<bool>) {
        with(&self.state, |s| s.serial_string = set);
    }

    /// The descriptors the function is enabled with.
    pub fn descriptors(&self) -> Option<Vec<u8>> {
        with(&self.state, |s| s.descriptors.clone())
    }

    /// How many times `enable` has succeeded.
    pub fn enables(&self) -> u32 {
        with(&self.state, |s| s.enables)
    }

    /// Makes the next `next_event` take `wait` before it answers, as a call stuck in the kernel
    /// does.
    pub fn stall_next_event(&self, wait: Duration) {
        with(&self.state, |s| s.stall_next = Some(wait));
    }

    /// How many sessions were parked, and how many of those were taken down because nothing took
    /// them up.
    pub fn parks(&self) -> (u32, u32) {
        with(&self.state, |s| (s.parks, s.parked_dropped))
    }

    /// Makes the next `count` calls to `enable` answer `Busy` with
    /// [`UsbFunction::enable_pending`] saying the enable is under way, as a backend that sets the
    /// function up off the caller's thread does.
    pub fn pend_enables(&self, count: u32) {
        with(&self.state, |s| s.pending_enables = count);
    }

    /// How many times `disable` has been called.
    pub fn disables(&self) -> u32 {
        with(&self.state, |s| s.disables)
    }

    /// How many times `restart` has been called.
    pub fn restarts(&self) -> u32 {
        with(&self.state, |s| s.restarts)
    }

    /// Makes `enable` fail with `kind` until this is called with `None`.
    pub fn refuse_enable(&self, kind: Option<ErrorKind>) {
        with(&self.state, |s| s.refuse_enable = kind);
    }

    /// What [`UsbFunction::enable_note`] says from now on, for an `enable` refused or done.
    pub fn set_enable_note(&self, note: Option<&'static str>) {
        with(&self.state, |s| s.enable_note = note);
    }

    /// The controller lets go of the function: `next_event` fails with `Unavailable` until it
    /// is disabled and enabled again.
    pub fn release(&self) {
        with(&self.state, |s| s.released = true);
    }

    /// Something happens on the wire. Use [`request`](Self::request) for a control request
    /// that carries data from the host.
    pub fn event(&self, event: UsbFunctionEvent) {
        with(&self.state, |s| s.events.push_back((event, Vec::new())));
    }

    /// The host makes a control request with a `wLength` of `length`, and `data` as its data
    /// stage if it sends one.
    pub fn request(&self, setup: ControlSetup, length: u16, data: &[u8]) {
        let event = UsbFunctionEvent::Setup { setup, length };
        with(&self.state, |s| s.events.push_back((event, data.to_vec())));
    }

    /// The host takes no data stage until it is told to (`held` true), or goes back to taking
    /// each at once. A stage begun while it holds them is `Timeout` and stays under way until
    /// [`end_stage`](Self::end_stage) or [`abandon_stage`](Self::abandon_stage).
    pub fn hold_stages(&self, held: bool) {
        with(&self.state, |s| s.holds_stages = held);
    }

    /// The host ends the data stage under way, taking or sending all of it.
    pub fn end_stage(&self) {
        with(&self.state, |s| {
            if let Some(stage) = s.stage.as_mut() {
                stage.ended = Some(Ok(()));
            }
        });
    }

    /// The host abandons the data stage under way (a new request, a reset).
    pub fn abandon_stage(&self) {
        with(&self.state, |s| {
            if let Some(stage) = s.stage.as_mut() {
                stage.ended = Some(Err(ErrorKind::Unavailable));
            }
        });
    }

    /// Whether a data stage is under way: begun, and not yet reported ended by `control_end`.
    pub fn stage_under_way(&self) -> bool {
        with(&self.state, |s| s.stage.is_some())
    }

    /// Every control request the function has dealt with, and how.
    pub fn answers(&self) -> Vec<(ControlSetup, ControlAnswer)> {
        with(&self.state, |s| s.answers.clone())
    }

    pub fn is_configured(&self) -> bool {
        with(&self.state, |s| s.configured)
    }

    pub fn is_halted(&self, endpoint: u8) -> bool {
        with(&self.state, |s| s.halted.contains(&endpoint))
    }

    /// The host sends `data` to the OUT endpoint `endpoint`.
    pub fn host_sends(&self, endpoint: u8, data: &[u8]) {
        with(&self.state, |s| {
            s.from_host.push_back((endpoint, data.to_vec()));
        });
    }

    pub fn host_received(&self) -> Vec<(u8, Vec<u8>)> {
        with(&self.state, |s| s.to_host.clone())
    }

    /// The host stops (`busy` true) or goes back to taking what the IN endpoint `endpoint` is
    /// handed. While it is stopped a `write` to the endpoint times out and takes nothing.
    pub fn set_busy(&self, endpoint: u8, busy: bool) {
        with(&self.state, |s| {
            s.busy.retain(|e| *e != endpoint);
            if busy {
                s.busy.push(endpoint);
            }
        });
    }
}

impl UsbFunction for MockUsbFunction {
    type Error = ErrorKind;

    fn interface_name(&mut self, into: &mut [u8]) -> Result<Option<usize>, ErrorKind> {
        with(&self.state, |s| {
            let Some(name) = s.interface.as_deref().filter(|_| s.descriptors.is_some()) else {
                return Ok(None);
            };
            into.get_mut(..name.len())
                .ok_or(ErrorKind::InvalidInput)?
                .copy_from_slice(name);
            Ok(Some(name.len()))
        })
    }

    fn enable_note(&self) -> Option<&'static str> {
        with(&self.state, |s| s.enable_note)
    }

    fn enable_pending(&self) -> bool {
        with(&self.state, |s| s.enable_pending)
    }

    fn serial_string_set(&mut self) -> Result<Option<bool>, ErrorKind> {
        with(&self.state, |s| {
            Ok(s.serial_string.filter(|_| s.descriptors.is_some()))
        })
    }

    fn net_counters(&mut self) -> Result<Option<NetCounters>, ErrorKind> {
        with(&self.state, |s| {
            Ok(s.net.filter(|_| s.descriptors.is_some()))
        })
    }

    fn net_probe(&mut self) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.descriptors.is_none() || !s.probe_sends {
                return Ok(false);
            }
            let Some(net) = s.net.as_mut() else {
                return Ok(false);
            };
            s.probes += 1;
            if !s.wedged {
                net.tx_packets += 1;
            }
            Ok(true)
        })
    }

    fn controller_interrupts(&mut self) -> Result<Option<u64>, ErrorKind> {
        with(&self.state, |s| {
            Ok(s.interrupts.filter(|_| s.descriptors.is_some()))
        })
    }

    fn controller_look(&mut self) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.looks_taken {
                s.looks += 1;
            }
            Ok(s.looks_taken)
        })
    }

    fn controller_record(&mut self) -> Result<bool, ErrorKind> {
        with(&self.state, |s| {
            if s.looks_taken {
                s.records.push(s.looks);
            }
            Ok(s.looks_taken)
        })
    }

    fn park(&mut self) -> bool {
        if self.parked_here.is_some() {
            return false;
        }
        let parked = with(&self.state, |s| {
            if s.descriptors.is_none() || s.released || s.parked.is_some() {
                return None;
            }
            s.parks += 1;
            s.parked = Some(s.parks);
            s.parked
        });
        self.parked_here = parked;
        parked.is_some()
    }

    fn took_up(&self) -> Option<TookUp> {
        with(&self.state, |s| s.took_up)
    }

    fn enable(&mut self, descriptors: &[u8]) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            s.took_up = None;
            s.enable_pending = s.pending_enables > 0;
            if s.enable_pending {
                s.pending_enables -= 1;
                return Err(ErrorKind::Busy);
            }
            if s.parked.take().is_some() {
                if s.descriptors.as_deref() == Some(descriptors) {
                    // Taken up as it is: what the host set up is told again, first.
                    s.took_up = Some(TookUp::Adopted);
                    if let Some((setup, length, data)) = s.pending.take() {
                        s.events
                            .push_front((UsbFunctionEvent::Setup { setup, length }, data));
                    }
                    if s.suspended {
                        s.events
                            .push_front((UsbFunctionEvent::Suspended, Vec::new()));
                    }
                    if s.configured {
                        s.configured = false;
                        s.events
                            .push_front((UsbFunctionEvent::Configured, Vec::new()));
                    }
                    return Ok(());
                }
                s.took_up = Some(TookUp::Replaced);
                s.take_down();
            }
            if s.descriptors.is_some() {
                // Restarted, or let go by the controller: bound again on what it was enabled with.
                if s.released && s.descriptors.as_deref() == Some(descriptors) {
                    if let Some(kind) = s.refuse_enable {
                        return Err(kind);
                    }
                    s.released = false;
                    if s.heal {
                        s.wedged = false;
                    }
                    s.enables += 1;
                    return Ok(());
                }
                return Err(ErrorKind::Busy);
            }
            UsbDescriptors::parse(descriptors)?;
            if let Some(kind) = s.refuse_enable {
                return Err(kind);
            }
            s.descriptors = Some(descriptors.to_vec());
            s.released = false;
            if s.heal {
                s.wedged = false;
            }
            s.enables += 1;
            Ok(())
        })
    }

    #[cfg(all(feature = "std", unix))]
    fn wait_handle(&self) -> Option<crate::blocks::BufferHandle<'_>> {
        use super::std::os::fd::AsFd;
        self.wait_file
            .as_deref()
            .map(|file| crate::blocks::BufferHandle::from(file.as_fd()))
    }

    #[cfg(all(feature = "std", unix))]
    fn endpoint_handles(&self) -> Result<[crate::blocks::BufferHandle<'_>; 2], ErrorKind> {
        use super::std::os::fd::AsFd;
        if !with(&self.state, |s| s.descriptors.is_some()) {
            return Err(ErrorKind::Unavailable);
        }
        let files = self
            .endpoint_files
            .as_deref()
            .ok_or(ErrorKind::Unsupported)?;
        Ok([
            crate::blocks::BufferHandle::from(files[0].as_fd()),
            crate::blocks::BufferHandle::from(files[1].as_fd()),
        ])
    }

    /// Without descriptors there is nothing to lend.
    #[cfg(not(all(feature = "std", unix)))]
    fn endpoint_handles(&self) -> Result<[crate::blocks::BufferHandle<'_>; 2], ErrorKind> {
        Err(ErrorKind::Unsupported)
    }

    fn disable(&mut self) -> Result<(), ErrorKind> {
        let parked_here = self.parked_here.take();
        with(&self.state, |s| s.disables += 1);
        with(&self.state, |s| match parked_here {
            // Parked by this handle: taken down only if nothing took it up.
            Some(park) => {
                if s.parked == Some(park) {
                    s.parked = None;
                    s.parked_dropped += 1;
                    s.take_down();
                }
            }
            None => s.take_down(),
        });
        Ok(())
    }

    /// Off the controller with the descriptors kept, as a let-go: the host's state goes, and the
    /// next `enable` with the same descriptors binds again.
    fn restart(&mut self) -> Result<(), ErrorKind> {
        if self.parked_here.is_some() {
            return self.disable();
        }
        with(&self.state, |s| {
            s.restarts += 1;
            if s.descriptors.is_some() {
                s.released = true;
                s.configured = false;
                s.suspended = false;
                s.pending = None;
                s.stage = None;
                s.halted.clear();
                s.events.clear();
            }
        });
        Ok(())
    }

    fn next_event(&mut self) -> Result<Option<UsbFunctionEvent>, ErrorKind> {
        #[cfg(feature = "std")]
        if let Some(wait) = with(&self.state, |s| s.stall_next.take()) {
            super::std::thread::sleep(wait);
        }
        with(&self.state, |s| {
            if s.descriptors.is_none() || s.released {
                return Err(ErrorKind::Unavailable);
            }
            // The host sends nothing more on endpoint 0 while it has a stage to end.
            if s.stage.as_ref().is_some_and(|stage| stage.ended.is_none()) {
                return Ok(None);
            }
            s.answer(ControlAnswer::Stalled);
            let Some((event, data)) = s.events.pop_front() else {
                return Ok(None);
            };
            match event {
                UsbFunctionEvent::Configured => {
                    s.configured = true;
                    s.halted.clear();
                }
                UsbFunctionEvent::Deconfigured => {
                    s.configured = false;
                    s.suspended = false;
                    s.halted.clear();
                }
                UsbFunctionEvent::Setup { setup, length } => {
                    s.pending = Some((setup, length, data));
                }
                UsbFunctionEvent::Suspended => s.suspended = true,
                UsbFunctionEvent::Resumed => s.suspended = false,
            }
            Ok(Some(event))
        })
    }

    fn control_in(&mut self, data: &[u8], _timeout: Duration) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            let length = s.pending(true)?;
            let sent = &data[..data.len().min(usize::from(length))];
            s.stage(ControlAnswer::In(sent.to_vec()), sent.len())
        })
    }

    fn control_out(&mut self, data: &mut [u8], _timeout: Duration) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            let length = usize::from(s.pending(false)?);
            if data.len() < length {
                return Err(ErrorKind::InvalidInput);
            }
            let sent = s.pending.as_ref().map_or(&[][..], |(_, _, sent)| sent);
            let sent = &sent[..sent.len().min(length)];
            if s.holds_stages {
                return s.stage(ControlAnswer::Out, sent.len());
            }
            let n = copy(sent, data);
            s.answer(ControlAnswer::Out);
            Ok(n)
        })
    }

    fn control_end(&mut self, data: &mut [u8]) -> Result<Option<usize>, ErrorKind> {
        with(&self.state, |s| {
            let Some(stage) = s.stage.as_ref() else {
                return Err(ErrorKind::InvalidInput);
            };
            match stage.ended {
                None => return Ok(None),
                Some(Err(kind)) => {
                    s.stage = None;
                    return Err(kind);
                }
                Some(Ok(())) => {}
            }
            if stage.answer == ControlAnswer::Out && data.len() < stage.sent {
                return Err(ErrorKind::InvalidInput);
            }
            let Some(stage) = s.stage.take() else {
                return Err(ErrorKind::InvalidInput);
            };
            let n = if stage.answer == ControlAnswer::Out {
                copy(&stage.from_host[..stage.sent], data)
            } else {
                stage.sent
            };
            s.answers.push((stage.setup, stage.answer));
            Ok(Some(n))
        })
    }

    fn control_stall(&mut self) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if s.descriptors.is_none() {
                return Err(ErrorKind::Unavailable);
            }
            if s.pending.is_none() {
                return Err(ErrorKind::InvalidInput);
            }
            s.answer(ControlAnswer::Stalled);
            Ok(())
        })
    }

    fn set_halt(&mut self, endpoint: u8, halted: bool) -> Result<(), ErrorKind> {
        with(&self.state, |s| {
            if s.usable(endpoint)?.attributes & 3 == 1 {
                return Err(ErrorKind::Unsupported);
            }
            s.halted.retain(|e| *e != endpoint);
            if halted {
                s.halted.push(endpoint);
            }
            Ok(())
        })
    }

    fn read(
        &mut self,
        endpoint: u8,
        data: &mut [u8],
        _timeout: Duration,
    ) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            if s.usable(endpoint)?.address & 0x80 != 0 {
                return Err(ErrorKind::InvalidInput);
            }
            if s.iso_bytes(endpoint)
                .is_some_and(|bytes| data.len() < bytes as usize)
            {
                return Err(ErrorKind::InvalidInput);
            }
            let at = s.from_host.iter().position(|(e, _)| *e == endpoint);
            let (_, next) = at
                .and_then(|at| s.from_host.remove(at))
                .ok_or(ErrorKind::Timeout)?;
            Ok(copy(&next, data))
        })
    }

    fn write(&mut self, endpoint: u8, data: &[u8], _timeout: Duration) -> Result<usize, ErrorKind> {
        with(&self.state, |s| {
            if s.usable(endpoint)?.address & 0x80 == 0 {
                return Err(ErrorKind::InvalidInput);
            }
            if s.iso_bytes(endpoint)
                .is_some_and(|bytes| data.len() > bytes as usize)
            {
                return Err(ErrorKind::InvalidInput);
            }
            if s.busy.contains(&endpoint) {
                return Err(ErrorKind::Timeout);
            }
            s.to_host.push((endpoint, data.to_vec()));
            Ok(data.len())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::std;
    use super::*;

    const WAIT: Duration = Duration::from_millis(1);

    #[test]
    fn registers_read_back_refuse_out_of_range_and_modify() {
        let mut regs = MockRegisters::new(0x10);
        let probe = regs.clone();
        probe.set(4, 0b1100);
        regs.modify32(4, 0b0100, 0b0001).unwrap();
        assert_eq!(regs.read32(4), Ok(0b1001));
        assert_eq!(regs.read32(0x10), Err(ErrorKind::InvalidInput));
        regs.write_block(8, &[1, 2]).unwrap();
        assert_eq!(probe.writes(), [(4, 0b1001), (8, 1), (12, 2)]);
    }

    #[test]
    fn interrupts_arrive_only_while_enabled() {
        let mut irq = MockInterrupt::new();
        let line = irq.clone();
        line.fire(1);
        assert_eq!(irq.wait(Some(WAIT)), Ok(None));
        irq.enable().unwrap();
        assert!(line.enabled());
        line.fire(2);
        let event = irq.wait(None).unwrap().unwrap();
        assert_eq!((event.count, event.timestamp_ns), (1, 2));
        irq.disable().unwrap();
        line.fire(3);
        assert_eq!(irq.wait(Some(WAIT)), Ok(None));
    }

    #[test]
    fn dma_needs_a_sync_before_the_cpu_can_touch_it() {
        let mut dma = MockDma::new();
        let block = dma.clone();
        let buffer = dma.allocate(4).unwrap();
        dma.write(buffer.id, 0, &[1, 2]).unwrap();
        dma.sync_for_device(buffer.id).unwrap();
        block.device_write(buffer.id, 2, &[3, 4]);
        let mut out = [0; 4];
        assert_eq!(dma.read(buffer.id, 0, &mut out), Err(ErrorKind::Busy));
        dma.sync_for_cpu(buffer.id).unwrap();
        dma.read(buffer.id, 0, &mut out).unwrap();
        assert_eq!(out, [1, 2, 3, 4]);
        assert_eq!(
            dma.write(buffer.id, 3, &[0, 0]),
            Err(ErrorKind::InvalidInput)
        );
        dma.release(buffer.id).unwrap();
        assert_eq!(block.live_buffers(), 0);
        assert_eq!(dma.release(buffer.id), Err(ErrorKind::NotFound));
    }

    #[test]
    fn clocks_hold_state_and_rate() {
        let mut clocks = MockClocks::new();
        clocks.enable(2).unwrap();
        assert!(clocks.enabled(2));
        assert_eq!(clocks.set_rate_hz(2, 24_000_000), Ok(24_000_000));
        assert_eq!(clocks.rate_hz(2), Ok(24_000_000));
        clocks.disable(2).unwrap();
        assert!(!clocks.enabled(2));
    }

    #[test]
    fn memory_at_a_base_follows_on_from_it() {
        let mut dma = MockDma::at(0x4000_0000);
        assert_eq!(dma.allocate(16).unwrap().device_address, 0x4000_0000);
        assert_eq!(dma.allocate(0x1001).unwrap().device_address, 0x4000_1000);
        assert_eq!(dma.allocate(1).unwrap().device_address, 0x4000_3000);
        assert_eq!(MockDma::new().allocate(1).unwrap().device_address, 1 << 32);
    }

    #[test]
    fn counted_clocks_and_resets_refuse_an_index_past_the_last() {
        let mut clocks = MockClocks::counted(2);
        clocks.enable(1).unwrap();
        assert_eq!(clocks.enable(2), Err(ErrorKind::NotFound));
        assert_eq!(clocks.rate_hz(2), Err(ErrorKind::NotFound));
        assert!(!clocks.enabled(2));
        let mut reset = MockReset::counted(1);
        reset.assert(0).unwrap();
        assert_eq!(reset.deassert(1), Err(ErrorKind::NotFound));
        assert_eq!(reset.history(), [(0, true)]);
    }

    #[test]
    fn every_clock_turns_on_and_every_line_is_pulsed_up_to_the_last() {
        use crate::blocks::{MAX_LINES, enable_clocks, pulse_resets};
        let mut clocks = MockClocks::counted(3);
        assert_eq!(enable_clocks(&mut clocks), Ok(3));
        assert!((0..3).all(|c| clocks.enabled(c)));
        let mut none = MockClocks::counted(0);
        assert_eq!(enable_clocks(&mut none), Ok(0));
        // A block with no count stops at the most there can be.
        assert_eq!(enable_clocks(&mut MockClocks::new()), Ok(MAX_LINES));
        let mut reset = MockReset::counted(2);
        assert_eq!(pulse_resets(&mut reset), Ok(2));
        assert_eq!(
            reset.history(),
            [(0, true), (1, true), (0, false), (1, false)]
        );
    }

    #[test]
    fn a_uart_moves_bytes_both_ways() {
        let mut uart = MockUart::new();
        let far = uart.clone();
        uart.configure(UartFormat::new(115_200)).unwrap();
        assert_eq!(far.baud(), 115_200);
        assert_eq!(uart.write(&[1, 2]), Ok(2));
        assert_eq!(far.sent(), [1, 2]);
        let mut out = [0; 4];
        assert_eq!(uart.read(&mut out, WAIT), Ok(0));
        far.receive(&[3, 4]);
        assert_eq!(uart.read(&mut out[..1], WAIT), Ok(1));
        assert_eq!(uart.read(&mut out, WAIT), Ok(1));
        assert_eq!(out[0], 4);
    }

    #[test]
    fn reset_records_order() {
        let mut reset = MockReset::new();
        reset.assert(1).unwrap();
        reset.deassert(1).unwrap();
        assert_eq!(reset.history(), [(1, true), (1, false)]);
    }

    #[test]
    fn a_stream_cycles_buffers_and_jobs() {
        let mut stream = MockStream::new(2);
        let consumer = stream.clone();
        assert_eq!(stream.buffer_count(), 2);
        let buffer = stream.next_buffer().unwrap().unwrap();
        let frame = StreamFrame {
            buffer,
            bytes: 16,
            sequence: 1,
            identity: 7,
            timestamp_ns: 9,
            end_ns: 0,
        };
        stream.publish(frame).unwrap();
        assert_eq!(consumer.take_frame(), Some(frame));
        consumer.post_job(&[5, 6]);
        let mut small = [0; 1];
        assert_eq!(stream.next_job(&mut small), Err(ErrorKind::InvalidInput));
        let mut job = [0; 4];
        assert_eq!(stream.next_job(&mut job), Ok(Some(2)));
        assert_eq!(stream.next_job(&mut job), Ok(None));
        let bad = StreamFrame { buffer: 2, ..frame };
        assert_eq!(stream.publish(bad), Err(ErrorKind::InvalidInput));
    }

    #[test]
    fn a_stream_keeps_what_the_producer_writes_into_a_held_buffer() {
        let mut stream = MockStream::with_bytes(2, 8);
        let consumer = stream.clone();
        assert_eq!(stream.write(0, 0, &[1]), Err(ErrorKind::InvalidInput));
        let buffer = stream.next_buffer().unwrap().unwrap();
        assert_eq!(stream.write(buffer, 6, &[7, 8]), Ok(true));
        assert_eq!(
            stream.write(buffer, 7, &[7, 8]),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            stream.write(buffer, usize::MAX, &[1]),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(consumer.contents(buffer), [0, 0, 0, 0, 0, 0, 7, 8]);
        let frame = StreamFrame {
            buffer,
            bytes: 8,
            sequence: 1,
            identity: 0,
            timestamp_ns: 0,
            end_ns: 0,
        };
        stream.publish(frame).unwrap();
        assert_eq!(stream.write(buffer, 0, &[1]), Err(ErrorKind::InvalidInput));
        assert_eq!(MockStream::new(1).contents(0), []);
    }

    #[test]
    fn a_producer_reads_what_the_consumer_put_in_a_buffer_it_holds() {
        let mut stream = MockStream::with_bytes(2, 4);
        let consumer = stream.clone();
        consumer.fill(0, &[1, 2, 3, 4]);
        consumer.fill(1, &[0; 5]);
        let mut out = [0; 2];
        assert_eq!(stream.read(0, 0, &mut out), Err(ErrorKind::InvalidInput));
        let buffer = stream.next_buffer().unwrap().unwrap();
        assert_eq!(stream.read(buffer, 2, &mut out), Ok(true));
        assert_eq!(out, [3, 4]);
        assert_eq!(
            stream.read(buffer, 3, &mut out),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            stream.read(buffer, usize::MAX, &mut out),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(consumer.contents(1), [0; 4]);
    }

    #[test]
    fn a_stream_without_handles_says_so() {
        let mut stream = MockStream::with_bytes(1, 8);
        assert_eq!(
            stream.buffer_handle(0).map(|_| ()),
            Err(ErrorKind::InvalidInput),
            "not held"
        );
        let buffer = stream.next_buffer().unwrap().unwrap();
        assert_eq!(
            stream.buffer_handle(buffer).map(|_| ()),
            Err(ErrorKind::Unsupported)
        );
    }

    /// A file of `len` bytes with no name left, standing in for a dma-buf.
    #[cfg(unix)]
    fn backing(len: u64) -> std::os::fd::OwnedFd {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = std::format!(
            "lemnos-hal-mock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = lemnos_scratch::Scratch::adopt(std::env::temp_dir().join(name));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(len).unwrap();
        file.into()
    }

    #[cfg(unix)]
    fn through(handle: BufferHandle<'_>) -> std::fs::File {
        handle.fd().try_clone_to_owned().unwrap().into()
    }

    #[cfg(unix)]
    #[test]
    fn a_stream_lends_the_handle_of_a_buffer_the_producer_holds() {
        use std::os::unix::fs::FileExt;
        let mut stream = MockStream::with_handles(vec![backing(8), backing(16)]);
        let consumer = stream.clone();
        assert_eq!(stream.buffer_count(), 2);
        assert_eq!(
            stream.buffer_handle(0).map(|_| ()),
            Err(ErrorKind::InvalidInput),
            "not held"
        );
        assert_eq!(
            stream.buffer_handle(2).map(|_| ()),
            Err(ErrorKind::InvalidInput),
            "no such buffer"
        );
        let first = stream.next_buffer().unwrap().unwrap();
        let second = stream.next_buffer().unwrap().unwrap();
        // Two at once, as a block with an input and an output needs.
        let a = stream.buffer_handle(first).unwrap().unwrap();
        let b = stream.buffer_handle(second).unwrap().unwrap();
        assert_eq!(through(a.clone()).metadata().unwrap().len(), 8);
        assert_eq!(through(b.clone()).metadata().unwrap().len(), 16);
        // What hardware writes through the handle is what the consumer and `read` see.
        through(a.clone()).write_all_at(&[1, 2, 3], 5).unwrap();
        assert_eq!(consumer.contents(first), [0, 0, 0, 0, 0, 1, 2, 3]);
        let mut out = [0; 3];
        assert_eq!(stream.read(first, 5, &mut out), Ok(true));
        assert_eq!(out, [1, 2, 3]);
        // And what `write` and the consumer put in is behind the handle.
        assert_eq!(stream.write(first, 0, &[9, 8]), Ok(true));
        consumer.fill(second, &[7; 16]);
        let handle = stream.buffer_handle(first).unwrap().unwrap();
        through(handle).read_exact_at(&mut out, 0).unwrap();
        assert_eq!(out, [9, 8, 0]);
        let handle = stream.buffer_handle(second).unwrap().unwrap();
        through(handle).read_exact_at(&mut out, 13).unwrap();
        assert_eq!(out, [7; 3]);
        assert_eq!(
            stream.write(first, 7, &[1, 2]),
            Err(ErrorKind::InvalidInput),
            "the range check is the one a stream without handles makes"
        );
        // Published, it isn't the producer's to lend.
        let frame = StreamFrame {
            buffer: first,
            bytes: 8,
            sequence: 1,
            identity: 0,
            timestamp_ns: 0,
            end_ns: 0,
        };
        stream.publish(frame).unwrap();
        assert_eq!(
            stream.buffer_handle(first).map(|_| ()),
            Err(ErrorKind::InvalidInput)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_buffer_held_across_a_change_of_consumer_has_no_handle_until_taken_again() {
        let mut stream = MockStream::with_handles(vec![backing(8), backing(8)]);
        let consumer = stream.clone();
        let kept = stream.next_buffer().unwrap().unwrap();
        let sent = stream.next_buffer().unwrap().unwrap();
        let frame = StreamFrame {
            buffer: sent,
            bytes: 8,
            sequence: 1,
            identity: 0,
            timestamp_ns: 0,
            end_ns: 0,
        };
        stream.publish(frame).unwrap();
        consumer.post_job(&[1]);
        consumer.change_consumer();
        assert!(stream.buffer_handle(kept).unwrap().is_none());
        assert_eq!(consumer.take_frame(), None, "the old consumer's frame");
        assert_eq!(stream.next_job(&mut [0; 4]), Ok(None), "and its job");
        // What the old consumer had is free again, and has a handle when taken.
        assert_eq!(stream.next_buffer(), Ok(Some(sent)));
        assert!(stream.buffer_handle(sent).unwrap().is_some());
        // Publishing the stale buffer reaches no one and frees it.
        stream
            .publish(StreamFrame {
                buffer: kept,
                ..frame
            })
            .unwrap();
        assert_eq!(consumer.take_frame(), None);
        assert_eq!(stream.next_buffer(), Ok(Some(kept)));
        assert!(stream.buffer_handle(kept).unwrap().is_some());
    }

    fn info(address: u8) -> UsbDeviceInfo {
        UsbDeviceInfo {
            id: UsbDeviceId { bus: 1, address },
            vendor: 0x1234,
            product: 0x5678,
            class: 0,
            speed: crate::blocks::UsbSpeed::High,
        }
    }

    #[test]
    fn a_usb_host_enumerates_and_opens() {
        let mut host = MockUsbHost::new();
        let plugged = MockUsbDevice::new(&[9, 2]);
        host.plug(info(3), plugged.clone());
        host.plug(info(4), MockUsbDevice::new(&[]));
        let mut one = [info(0); 1];
        assert_eq!(host.enumerate(&mut one), Ok(2));
        assert_eq!(one[0].id.address, 3);

        let mut device = host.open(one[0].id).unwrap();
        let mut descriptor = [0; 8];
        assert_eq!(device.config_descriptor(0, &mut descriptor), Ok(2));
        device.claim_interface(1).unwrap();
        assert_eq!(device.claim_interface(1), Err(ErrorKind::Busy));
        device.set_alternate(1, 2).unwrap();
        assert_eq!(
            (plugged.claimed(), plugged.alternate(1)),
            ([1].to_vec(), Some(2))
        );
        device.release_interface(1).unwrap();

        host.unplug(one[0].id);
        assert_eq!(host.open(one[0].id).err(), Some(ErrorKind::NotFound));
    }

    #[test]
    fn a_usb_device_transfers_in_every_form() {
        let mut device = MockUsbDevice::new(&[]);
        let probe = device.clone();
        let setup = ControlSetup {
            request_type: 0x80,
            request: 6,
            value: 0,
            index: 0,
        };
        let mut data = [0; 4];
        assert_eq!(device.bulk_in(1, &mut data, WAIT), Err(ErrorKind::Timeout));
        probe.queue_in(&[1, 2]);
        assert_eq!(device.control_in(setup, &mut data, WAIT), Ok(2));
        probe.queue_in(&[3]);
        assert_eq!(device.bulk_in(1, &mut data, WAIT), Ok(1));
        probe.queue_in(&[4]);
        assert_eq!(device.interrupt_in(2, &mut data, WAIT), Ok(1));
        assert_eq!(device.bulk_out(3, &[8], WAIT), Ok(1));
        assert_eq!(device.control_out(setup, &[9], WAIT), Ok(1));
        assert_eq!(probe.written(), [(3, [8].to_vec()), (0, [9].to_vec())]);
        assert_eq!(probe.controls(), [setup, setup]);

        probe.queue_iso(&[7, 7]);
        let mut iso = [0; 4];
        let mut packets = [IsoPacket::default(); 2];
        assert_eq!(
            device.iso_in_next(&mut iso, &mut packets, WAIT),
            Err(ErrorKind::InvalidInput),
            "no stream started"
        );
        assert_eq!(
            device.iso_in_start(4, 0, 2, 2),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(
            device.iso_in_start(4, 4, 65, 2),
            Err(ErrorKind::InvalidInput)
        );
        device.iso_in_start(4, 4, 2, 2).unwrap();
        assert_eq!(device.iso_in_start(4, 4, 2, 2), Err(ErrorKind::Busy));
        assert_eq!(probe.iso_stream(), Some((4, 4, 2, 2)));
        assert_eq!(
            device.iso_in_next(&mut iso[..3], &mut packets, WAIT),
            Err(ErrorKind::InvalidInput)
        );
        device.iso_in_next(&mut iso, &mut packets, WAIT).unwrap();
        assert_eq!((packets[0].received, packets[0].ok), (2, true));
        assert_eq!((packets[1].received, packets[1].ok), (0, false));
        assert_eq!(packets[1].capacity, 2);
        assert_eq!(iso, [7, 7, 0, 0]);
        assert_eq!(probe.iso_taken(), 1);
        device.iso_in_stop().unwrap();
        assert_eq!(probe.iso_stream(), None);
        device.iso_in_stop().unwrap();
    }

    /// The mock's isochronous errors are the forms `backends/linux` gives for the same calls. A
    /// wrong shape or no stream is `InvalidInput` (the usbfs ioctl's EINVAL); a device that has left
    /// is `Unavailable` (ENODEV). A mock error no real call returns would let a driver handle a
    /// failure that cannot happen, so the set is pinned to the Linux mapping here.
    #[test]
    fn the_iso_errors_the_mock_gives_are_the_ones_the_linux_backend_maps() {
        assert_eq!(ErrorKind::from_errno(22), ErrorKind::InvalidInput);
        assert_eq!(ErrorKind::from_errno(19), ErrorKind::Unavailable);
        let mut device = MockUsbDevice::new(&[]);
        let mut iso = [0u8; 4];
        let mut packets = [IsoPacket::default(); 2];
        assert_eq!(
            device.iso_in_next(&mut iso, &mut packets, WAIT),
            Err(ErrorKind::InvalidInput)
        );
        device.iso_in_start(4, 4, 2, 2).unwrap();
        assert_eq!(
            device.iso_in_next(&mut iso[..3], &mut packets, WAIT),
            Err(ErrorKind::InvalidInput)
        );
        device.unplug();
        assert_eq!(
            device.iso_in_next(&mut iso, &mut packets, WAIT),
            Err(ErrorKind::Unavailable)
        );
    }

    #[test]
    fn a_kernel_driver_holds_an_interface_until_it_is_detached_and_is_not_put_back() {
        let mut device = MockUsbDevice::new(&[]);
        let probe = device.clone();
        probe.bind_kernel_driver(1);
        assert_eq!(device.claim_interface(1), Err(ErrorKind::Busy));
        assert_eq!(device.detach_kernel_driver(1), Ok(()));
        assert!(!probe.kernel_driver_bound(1));
        device.claim_interface(1).unwrap();
        // Nothing bound: still fine, and it doesn't take the claim away.
        assert_eq!(device.detach_kernel_driver(1), Ok(()));
        assert_eq!(device.detach_kernel_driver(0), Ok(()));
        assert_eq!(probe.claimed(), [1]);
        assert_eq!(probe.detaches(), [1, 1, 0]);
        device.release_interface(1).unwrap();
        assert!(!probe.kernel_driver_bound(1), "release re-attaches nothing");
    }

    #[test]
    fn a_reset_that_keeps_the_device_keeps_the_handle_and_its_claims() {
        let mut device = MockUsbDevice::new(&[9, 2]);
        let probe = device.clone();
        device.claim_interface(0).unwrap();
        device.set_alternate(0, 3).unwrap();
        probe.fail_next_reset(ErrorKind::Timeout);
        assert_eq!(device.reset(), Err(ErrorKind::Timeout));
        assert_eq!(
            probe.alternate(0),
            Some(3),
            "a failed reset changes nothing"
        );
        assert_eq!(device.reset(), Ok(()));
        assert_eq!(probe.resets(), 2);
        assert_eq!(probe.claimed(), [0]);
        assert_eq!(probe.alternate(0), None);
        assert_eq!(device.config_descriptor(0, &mut [0; 2]), Ok(2));
    }

    #[test]
    fn a_reset_that_re_enumerates_leaves_the_handle_dead_for_every_call() {
        let mut device = MockUsbDevice::new(&[9, 2]);
        let probe = device.clone();
        probe.reset_reenumerates(true);
        probe.queue_in(&[1]);
        probe.queue_iso(&[1]);
        assert_eq!(device.reset(), Err(ErrorKind::Unavailable));
        assert!(probe.is_gone());

        let gone = Err(ErrorKind::Unavailable);
        let setup = ControlSetup {
            request_type: 0x80,
            request: 6,
            value: 0,
            index: 0,
        };
        let mut data = [0; 4];
        let mut packets = [IsoPacket {
            capacity: 2,
            ..IsoPacket::default()
        }];
        assert_eq!(device.reset(), Err(ErrorKind::Unavailable));
        assert_eq!(device.config_descriptor(0, &mut data), gone);
        assert_eq!(device.detach_kernel_driver(0), Err(ErrorKind::Unavailable));
        assert_eq!(device.claim_interface(0), Err(ErrorKind::Unavailable));
        assert_eq!(device.release_interface(0), Err(ErrorKind::Unavailable));
        assert_eq!(device.set_alternate(0, 1), Err(ErrorKind::Unavailable));
        assert_eq!(device.control_in(setup, &mut data, WAIT), gone);
        assert_eq!(device.control_out(setup, &[1], WAIT), gone);
        assert_eq!(device.bulk_in(1, &mut data, WAIT), gone);
        assert_eq!(device.bulk_out(1, &[1], WAIT), gone);
        assert_eq!(device.interrupt_in(1, &mut data, WAIT), gone);
        assert_eq!(device.iso_in_start(1, 2, 1, 4), Err(ErrorKind::Unavailable));
        assert_eq!(
            device.iso_in_next(&mut data, &mut packets, WAIT),
            Err(ErrorKind::Unavailable)
        );
        assert_eq!(probe.resets(), 2);
        assert_eq!(probe.written(), []);
    }

    /// One vendor interface with a bulk endpoint each way, at full speed, and no strings.
    const GADGET: [u8; 50] = [
        18, 1, 0x00, 0x02, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0x00, 0x01, 0, 0, 0,
        1, // device
        9, 2, 32, 0, 1, 1, 0, 0x80, 50, // configuration
        9, 4, 0, 0, 2, 0xff, 0, 0, 0, // interface
        7, 5, 0x81, 2, 64, 0, 0, // bulk IN 1
        7, 5, 0x02, 2, 64, 0, 0, // bulk OUT 2
    ];

    fn vendor_request(request_type: u8, request: u8) -> ControlSetup {
        ControlSetup {
            request_type,
            request,
            value: 2,
            index: 0,
        }
    }

    #[test]
    fn a_usb_function_connects_and_moves_data_only_while_configured() {
        let mut function = MockUsbFunction::new();
        let host = function.clone();
        let mut data = [0; 2];
        let off = Err(ErrorKind::Unavailable);
        assert_eq!(function.next_event(), Err(ErrorKind::Unavailable));
        assert_eq!(function.read(2, &mut data, WAIT), off);
        assert_eq!(function.enable(&[1, 2]), Err(ErrorKind::InvalidInput));
        function.enable(&GADGET).unwrap();
        assert_eq!(function.enable(&GADGET), Err(ErrorKind::Busy));
        assert_eq!(host.descriptors(), Some(GADGET.to_vec()));

        assert_eq!(function.write(0x81, &[6], WAIT), off, "not configured yet");
        host.event(UsbFunctionEvent::Configured);
        assert_eq!(
            function.next_event(),
            Ok(Some(UsbFunctionEvent::Configured))
        );
        assert_eq!(function.next_event(), Ok(None));
        host.host_sends(2, &[5]);
        assert_eq!(function.read(2, &mut data, WAIT), Ok(1));
        assert_eq!(function.read(2, &mut data, WAIT), Err(ErrorKind::Timeout));
        assert_eq!(function.write(0x81, &[6], WAIT), Ok(1));
        assert_eq!(host.host_received(), [(0x81, [6].to_vec())]);
        let wrong = Err(ErrorKind::InvalidInput);
        assert_eq!(
            function.read(0x81, &mut data, WAIT),
            wrong,
            "an IN endpoint"
        );
        assert_eq!(function.write(2, &[1], WAIT), wrong, "an OUT endpoint");
        assert_eq!(function.write(0x83, &[1], WAIT), wrong, "not in the set");

        function.set_halt(0x81, true).unwrap();
        assert!(host.is_halted(0x81));
        function.set_halt(0x81, false).unwrap();
        assert!(!host.is_halted(0x81));
        function.set_halt(2, true).unwrap();
        assert_eq!(function.set_halt(3, true), Err(ErrorKind::InvalidInput));

        // A reset or a pull: no configuration, no halts, and no need to enable again.
        host.event(UsbFunctionEvent::Deconfigured);
        assert_eq!(
            function.next_event(),
            Ok(Some(UsbFunctionEvent::Deconfigured))
        );
        assert!(!host.is_halted(2));
        assert_eq!(function.write(0x81, &[6], WAIT), off);
        assert_eq!(function.set_halt(2, true), Err(ErrorKind::Unavailable));
        host.event(UsbFunctionEvent::Configured);
        function.next_event().unwrap();
        assert_eq!(function.write(0x81, &[7], WAIT), Ok(1));

        function.disable().unwrap();
        assert_eq!(function.disable(), Ok(()));
        assert_eq!(host.descriptors(), None);
        assert_eq!(function.write(0x81, &[6], WAIT), off);
        function.enable(&GADGET).unwrap();
        assert_eq!(host.enables(), 2);
    }

    #[test]
    fn a_held_data_stage_times_out_goes_on_and_ends_later() {
        let mut function = MockUsbFunction::new();
        let host = function.clone();
        function.enable(&GADGET).unwrap();
        host.hold_stages(true);
        let to_host = vendor_request(0xc0, 1);
        host.request(to_host, 2, &[]);
        host.event(UsbFunctionEvent::Suspended);
        function.next_event().unwrap();
        assert_eq!(function.control_in(&[1, 2], WAIT), Err(ErrorKind::Timeout));
        assert!(host.stage_under_way());
        // Nothing new comes while the host has the stage to end, and no second answer is taken.
        assert_eq!(function.next_event(), Ok(None));
        assert_eq!(
            function.control_in(&[1], WAIT),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(function.control_end(&mut []), Ok(None));
        host.end_stage();
        assert_eq!(function.control_end(&mut []), Ok(Some(2)));
        assert!(!host.stage_under_way());
        assert_eq!(function.control_end(&mut []), Err(ErrorKind::InvalidInput));
        assert_eq!(function.next_event(), Ok(Some(UsbFunctionEvent::Suspended)));

        // An OUT stage: its bytes come with its end, into room for all of them.
        let from_host = vendor_request(0x40, 2);
        host.request(from_host, 3, &[7, 8, 9]);
        function.next_event().unwrap();
        let mut data = [0; 3];
        assert_eq!(
            function.control_out(&mut data, WAIT),
            Err(ErrorKind::Timeout)
        );
        host.end_stage();
        assert_eq!(
            function.control_end(&mut data[..2]),
            Err(ErrorKind::InvalidInput)
        );
        assert_eq!(function.control_end(&mut data), Ok(Some(3)));
        assert_eq!(data, [7, 8, 9]);

        // One the host abandons ends unavailable, and is no answer.
        host.request(to_host, 2, &[]);
        function.next_event().unwrap();
        assert_eq!(function.control_in(&[1, 2], WAIT), Err(ErrorKind::Timeout));
        host.abandon_stage();
        assert_eq!(function.control_end(&mut []), Err(ErrorKind::Unavailable));
        assert_eq!(
            host.answers(),
            [
                (to_host, ControlAnswer::In([1, 2].to_vec())),
                (from_host, ControlAnswer::Out),
            ]
        );
    }

    #[test]
    fn a_usb_function_answers_takes_or_stalls_a_control_request() {
        let mut function = MockUsbFunction::new();
        let host = function.clone();
        function.enable(&GADGET).unwrap();
        let none = Err(ErrorKind::InvalidInput);
        assert_eq!(function.control_in(&[1], WAIT), none);
        assert_eq!(function.control_stall(), Err(ErrorKind::InvalidInput));

        let to_host = vendor_request(0xc0, 1);
        host.request(to_host, 2, &[]);
        assert_eq!(
            function.next_event(),
            Ok(Some(UsbFunctionEvent::Setup {
                setup: to_host,
                length: 2
            }))
        );
        assert_eq!(function.control_out(&mut [0; 2], WAIT), none, "wrong way");
        assert_eq!(
            function.control_in(&[1, 2, 3], WAIT),
            Ok(2),
            "wLength bounds it"
        );
        assert_eq!(function.control_in(&[1], WAIT), none, "answered once");

        let from_host = vendor_request(0x40, 2);
        host.request(from_host, 3, &[7, 8, 9]);
        function.next_event().unwrap();
        let mut data = [0; 4];
        assert_eq!(function.control_in(&[1], WAIT), none, "wrong way");
        assert_eq!(
            function.control_out(&mut data[..2], WAIT),
            none,
            "too small"
        );
        assert_eq!(function.control_out(&mut data, WAIT), Ok(3));
        assert_eq!(data, [7, 8, 9, 0]);

        let no_data = vendor_request(0x40, 3);
        host.request(no_data, 0, &[]);
        function.next_event().unwrap();
        assert_eq!(function.control_out(&mut [], WAIT), Ok(0));

        host.request(to_host, 2, &[]);
        function.next_event().unwrap();
        assert_eq!(function.control_stall(), Ok(()));

        // Reading on without answering stalls the request.
        host.request(from_host, 3, &[1, 2, 3]);
        function.next_event().unwrap();
        assert_eq!(function.next_event(), Ok(None));
        assert_eq!(function.control_out(&mut data, WAIT), none);

        assert_eq!(
            host.answers(),
            [
                (to_host, ControlAnswer::In([1, 2].to_vec())),
                (from_host, ControlAnswer::Out),
                (no_data, ControlAnswer::Out),
                (to_host, ControlAnswer::Stalled),
                (from_host, ControlAnswer::Stalled),
            ]
        );
    }

    #[test]
    fn a_usb_function_the_controller_let_go_of_fails_until_it_is_enabled_again() {
        let mut function = MockUsbFunction::new();
        let host = function.clone();
        host.refuse_enable(Some(ErrorKind::NotFound));
        assert_eq!(function.enable(&GADGET), Err(ErrorKind::NotFound));
        assert_eq!(
            host.descriptors(),
            None,
            "nothing is left of a failed enable"
        );
        host.refuse_enable(None);
        function.enable(&GADGET).unwrap();
        host.release();
        assert_eq!(function.next_event(), Err(ErrorKind::Unavailable));
        assert_eq!(function.next_event(), Err(ErrorKind::Unavailable));
        function.disable().unwrap();
        function.enable(&GADGET).unwrap();
        assert_eq!(function.next_event(), Ok(None));
    }
}
