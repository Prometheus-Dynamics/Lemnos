//! Which buffer of the `frames` stream is where, and the rules that make a frame the block wrote
//! be the frame the stream's consumer reads.
//!
//! The stream's memory is the host's: one dma-buf per buffer, made anew for every consumer. The
//! module writes a buffer through a dma-buf it pinned when it was given it. So for each buffer
//! there are two questions, and a frame goes out only when both answers are yes:
//!
//! - does the driver hold the buffer on the stream (it has never been published, or it came
//!   back), and
//! - is the dma-buf the module has for that buffer the one behind that hold.
//!
//! The second is settled by handing the module the hold's handle: the module pins it and makes
//! it the buffer's memory, or says it already is, or says the block is writing the buffer now
//! (then it is asked again when that frame is finished). A hold whose consumer has gone has no
//! handle: it is given up, and comes back as a hold on the next consumer's memory.
//!
//! The block is never stopped for any of this. Memory the block may still be writing stays the
//! module's, pinned, until the block is done with that buffer; only then is it swapped. A frame
//! finished into a consumer's memory after that consumer left reaches no one.

use lemnos_core::Result;
use lemnos_hal::blocks::StreamFrame;
use lemnos_hal::{ErrorKind, StartState, StreamEndpoint, StreamStart};

use crate::hw::{Channel, Finished, Hardware, InProgress};

/// The most buffers a stream may have (`LEMNOS_STREAM_MAX_OWN_BUFFERS`).
pub const MAX_BUFFERS: usize = 64;

/// The most frames announced at their start and not yet ended. A start ends when its frame
/// finishes, so at most two are open in a steady stream (one finishing, the next begun); a full
/// table ends its oldest as abandoned.
const OPEN_STARTS: usize = 4;

/// The producer's end of the `frames` stream.
pub type Frames = dyn StreamEndpoint<Error = ErrorKind> + Send;

/// What the module said to a buffer's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Set {
    /// The buffer's memory is that dma-buf now (or already was).
    Done,
    /// The block has the buffer: ask again when its frame is finished.
    Busy,
    /// Not memory the block can take: not a dma-buf it can map, or smaller than a frame.
    Refused,
}

#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    /// The driver holds the buffer on the stream.
    held: bool,
    /// The module's memory for the buffer is this hold's.
    matched: bool,
    /// The module published the buffer: what its return must carry.
    fence: Option<u32>,
    /// The module refused the memory behind this hold.
    refused: bool,
}

/// The state of every buffer of the `frames` stream, on both sides.
#[derive(Debug)]
pub struct Relay {
    slots: [Slot; MAX_BUFFERS],
    count: u32,
    /// The stream's buffers have no handles: there is nothing to give the block.
    no_handles: bool,
    /// Frames the block finished that reached no one.
    lost: u64,
    /// The stream this relay serves: the image's or the embedded data's.
    channel: Channel,
    /// Added to each finished frame's block sequence: the frame stream's numbering continues from
    /// where a rebound instance's predecessor left it (see [`Relay::continue_sequence`]).
    sequence_base: u64,
    /// The sequence the next finished frame takes, from every finished frame, published or not.
    next_sequence: u64,
    /// The sequence of the last frame published on this stream. A frame published after a newer
    /// one is never published: its sequence is not above this, so it is dropped and counted.
    published: Option<u64>,
    /// Frames announced at their start whose end is not yet said: buffer, sequence, start time.
    open: [Option<(u32, u64, u64)>; OPEN_STARTS],
    /// The sequence of the last start looked at, announced or not: each is announced once.
    last_start: Option<u64>,
}

impl Relay {
    pub const fn new(channel: Channel) -> Self {
        Self {
            slots: [Slot {
                held: false,
                matched: false,
                fence: None,
                refused: false,
            }; MAX_BUFFERS],
            count: 0,
            no_handles: false,
            lost: 0,
            channel,
            sequence_base: 0,
            next_sequence: 0,
            published: None,
            open: [None; OPEN_STARTS],
            last_start: None,
        }
    }

    /// The sequence the next frame this relay finishes takes. Read by `resume_record`.
    pub const fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    /// Continues the frame numbering at `from`: the next frame finished takes `from`, and the
    /// block's own count (from zero at its start) is added to it from then on. A receiver resumed
    /// on a new instance calls this, so its frame sequence does not start again at zero.
    pub fn continue_sequence(&mut self, from: u64) {
        self.sequence_base = from;
        self.next_sequence = from;
    }

    /// The module's stream is new: it has no buffer's memory and has published nothing. What
    /// the driver holds on the `frames` stream, it still holds. Lost frames are counted from
    /// here, as the block's own counters are.
    pub fn restart(&mut self, count: u32) {
        self.count = count.min(MAX_BUFFERS as u32);
        self.no_handles = false;
        self.lost = 0;
        self.published = None;
        // The new module stream counts its starts from zero. What was open was ended before the
        // stop (`abandon_open`); anything left reaches no consumer that saw its start.
        self.open = [None; OPEN_STARTS];
        self.last_start = None;
        for slot in &mut self.slots {
            slot.matched = false;
            slot.fence = None;
            slot.refused = false;
        }
    }

    /// Whether the stream's buffers turned out to have no handles.
    pub const fn no_handles(&self) -> bool {
        self.no_handles
    }

    /// Whether the module refused the memory behind a buffer the driver holds now.
    pub fn refused(&self) -> bool {
        self.slots.iter().any(|s| s.held && s.refused)
    }

    /// Frames the block finished that reached no one.
    pub const fn lost(&self) -> u64 {
        self.lost
    }

    /// Buffers the stream has, as the module was made with them.
    pub const fn buffers(&self) -> u32 {
        self.count
    }

    /// Buffers the driver holds on the stream: its own, to arm or to have in flight. Zero while
    /// every buffer is with the consumer, held or published and not yet returned: then no frame
    /// can reach the block, and the wait is the consumer's.
    pub fn producer_held(&self) -> u32 {
        let held = self.slots[..self.count as usize]
            .iter()
            .filter(|slot| slot.held)
            .count();
        u32::try_from(held).unwrap_or(u32::MAX)
    }

    /// Buffers the consumer holds: every buffer the driver does not.
    pub fn consumer_held(&self) -> u32 {
        self.count - self.producer_held()
    }

    fn slot(&mut self, buffer: u32) -> Option<&mut Slot> {
        if buffer < self.count {
            self.slots.get_mut(buffer as usize)
        } else {
            None
        }
    }

    /// Gives up a hold with nothing behind it. Publishing it reaches no one and frees it, and
    /// it comes back from `next_buffer` as a hold on whatever is behind the stream then.
    fn give_up(&mut self, buffer: u32, frames: &mut Frames) {
        if let Some(slot) = self.slot(buffer) {
            slot.held = false;
            slot.matched = false;
        }
        let _ = frames.publish(StreamFrame {
            buffer,
            bytes: 0,
            sequence: 0,
            identity: 0,
            timestamp_ns: 0,
            end_ns: 0,
        });
    }

    /// Makes the module's memory for `buffer` be what is behind the driver's hold on it, and
    /// then gives the module the buffer back if it was waiting for it. Nothing happens for a
    /// buffer the driver doesn't hold or that is already settled. An error means the module's
    /// stream is over.
    pub fn settle(
        &mut self,
        buffer: u32,
        frames: &mut Frames,
        hw: &mut dyn Hardware,
    ) -> Result<()> {
        if !self.slot(buffer).is_some_and(|s| s.held && !s.matched) {
            return Ok(());
        }
        let set = match frames.buffer_handle(buffer) {
            Ok(Some(handle)) => hw.set_buffer(self.channel, buffer, handle.fd())?,
            Ok(None) => {
                self.give_up(buffer, frames);
                return Ok(());
            }
            Err(ErrorKind::Unsupported) => {
                self.no_handles = true;
                return Ok(());
            }
            // The stream says the driver doesn't hold it after all: believe the stream.
            Err(_) => {
                if let Some(slot) = self.slot(buffer) {
                    slot.held = false;
                }
                return Ok(());
            }
        };
        match set {
            Set::Done => {
                let Some(slot) = self.slot(buffer) else {
                    return Ok(());
                };
                slot.matched = true;
                if let Some(fence) = slot.fence.take() {
                    hw.give_back(self.channel, buffer, fence)?;
                }
            }
            Set::Busy => {}
            Set::Refused => {
                if let Some(slot) = self.slot(buffer) {
                    slot.refused = true;
                }
            }
        }
        Ok(())
    }

    /// Settles every buffer the driver holds: after the module's stream was made anew.
    pub fn settle_all(&mut self, frames: &mut Frames, hw: &mut dyn Hardware) -> Result<()> {
        for buffer in 0..self.count {
            self.settle(buffer, frames, hw)?;
        }
        Ok(())
    }

    /// Takes the buffers the stream has free (never handed out, given back, or a consumer's
    /// that left) and settles each. Bounded: a hold with nothing behind it is given up and may
    /// come straight back, and it is looked at once a call.
    pub fn take(&mut self, frames: &mut Frames, hw: &mut dyn Hardware) -> Result<()> {
        for _ in 0..self.count {
            let Ok(Some(buffer)) = frames.next_buffer() else {
                break;
            };
            let Some(slot) = self.slot(buffer) else {
                continue;
            };
            slot.held = true;
            slot.matched = false;
            slot.refused = false;
            self.settle(buffer, frames, hw)?;
        }
        Ok(())
    }

    /// Gives up every settled hold whose consumer has gone, so its buffer comes back as the
    /// next consumer's without waiting for the block to fill it first.
    pub fn sweep(&mut self, frames: &mut Frames) {
        for buffer in 0..self.count {
            let settled = self.slot(buffer).is_some_and(|s| s.held && s.matched);
            if settled && matches!(frames.buffer_handle(buffer), Ok(None)) {
                self.give_up(buffer, frames);
            }
        }
    }

    /// The block's latest frame start, read after the finished frames were moved. Announced to
    /// the consumer once, as started, when its frame can be published to that consumer: it is not
    /// finished already, the block has a buffer for it, and the driver holds that buffer on the
    /// memory in place (the rule a publish keeps). Otherwise nothing is said. A stream that cannot
    /// carry starts is not asked again for this one; nothing else changes. Allocates nothing.
    pub fn started(&mut self, now: &InProgress, frames: &mut Frames) {
        let Some(count) = now.count.checked_sub(1) else {
            return;
        };
        let sequence = count.wrapping_add(self.sequence_base);
        // Its frame finished already (it was moved before this read), or it was looked at.
        if sequence < self.next_sequence || self.last_start.is_some_and(|last| sequence <= last) {
            return;
        }
        self.last_start = Some(sequence);
        let Some(buffer) = now.buffer else {
            return;
        };
        let ready = self.slot(buffer).is_some_and(|s| s.held && s.matched);
        if !ready || !matches!(frames.buffer_handle(buffer), Ok(Some(_))) {
            return;
        }
        let start = StreamStart {
            buffer,
            sequence,
            start_ns: now.start_ns,
            state: StartState::Started,
        };
        // A full table: its oldest start is ended first, so no start is ever left without its end
        // and a reader never has more than the table's starts open.
        let free = match self.open.iter().position(Option::is_none) {
            Some(free) => free,
            None => {
                let oldest = self.oldest_open().unwrap_or(0);
                self.abandon(oldest, frames);
                oldest
            }
        };
        if frames.publish_start(start).is_ok() {
            self.open[free] = Some((buffer, sequence, now.start_ns));
        }
    }

    /// The open start with the lowest sequence.
    fn oldest_open(&self) -> Option<usize> {
        self.open
            .iter()
            .enumerate()
            .filter_map(|(at, open)| open.map(|(_, sequence, _)| (at, sequence)))
            .min_by_key(|&(_, sequence)| sequence)
            .map(|(at, _)| at)
    }

    /// Ends open start `at` as abandoned: its frame will not be published.
    fn abandon(&mut self, at: usize, frames: &mut Frames) {
        if let Some((buffer, sequence, start_ns)) = self.open.get_mut(at).and_then(Option::take) {
            let _ = frames.publish_start(StreamStart {
                buffer,
                sequence,
                start_ns,
                state: StartState::Abandoned,
            });
        }
    }

    /// Ends every open start as abandoned: the module's stream is stopping, and no frame begun on
    /// it is published after. Before a stop or a restart.
    pub fn abandon_open(&mut self, frames: &mut Frames) {
        while let Some(at) = self.oldest_open() {
            self.abandon(at, frames);
        }
    }

    /// Ends the open starts a finished frame settles: its own start, published or abandoned with
    /// it, and every older one, which no frame will publish now (frames go out in rising sequence).
    fn settle_starts(&mut self, sequence: u64, published: bool, frames: &mut Frames) {
        for at in 0..OPEN_STARTS {
            match self.open[at] {
                Some((_, open, _)) if open == sequence && published => self.open[at] = None,
                Some((_, open, _)) if open <= sequence => self.abandon(at, frames),
                _ => {}
            }
        }
    }

    /// The block finished a frame. It is published when the driver holds its buffer, the
    /// module's memory for it is that hold's, and the hold's consumer is still there: the
    /// consumer then reads what the block wrote. Otherwise nobody may see it: the buffer is
    /// settled again, or waits to be taken again. Whether it was published. A start announced
    /// for it ends with it: by the frame itself, or as abandoned.
    pub fn finished(
        &mut self,
        done: &Finished,
        frames: &mut Frames,
        hw: &mut dyn Hardware,
    ) -> Result<bool> {
        let sequence = done.sequence.wrapping_add(self.sequence_base);
        let published = self.finish(sequence, done, frames, hw);
        // An error ends the module's stream; the restart abandons what is open then.
        if let Ok(published) = published {
            self.settle_starts(sequence, published, frames);
        }
        published
    }

    fn finish(
        &mut self,
        sequence: u64,
        done: &Finished,
        frames: &mut Frames,
        hw: &mut dyn Hardware,
    ) -> Result<bool> {
        self.next_sequence = sequence.wrapping_add(1);
        let Some(slot) = self.slot(done.buffer) else {
            return Ok(false);
        };
        slot.fence = Some(done.fence);
        let ready = slot.held && slot.matched;
        if ready && self.published.is_some_and(|last| sequence <= last) {
            // Its buffer's wait finished after a newer frame was published. Published now it would
            // reach the consumer out of order, so it is dropped and counted. Its hold was given back
            // by the settle that ended the wait (a settle gives back the fence a finish left), so
            // nothing is given back here, and the fence is cleared so it is not given back twice.
            if let Some(slot) = self.slot(done.buffer) {
                slot.fence = None;
            }
            self.lost = self.lost.saturating_add(1);
            return Ok(false);
        }
        if ready && matches!(frames.buffer_handle(done.buffer), Ok(Some(_))) {
            let frame = StreamFrame {
                buffer: done.buffer,
                bytes: done.bytes,
                sequence,
                identity: 0,
                timestamp_ns: done.timestamp_ns,
                end_ns: 0,
            };
            let published = frames.publish(frame).is_ok();
            if published {
                self.published = Some(sequence);
            }
            if let Some(slot) = self.slot(done.buffer) {
                if published {
                    slot.held = false;
                    slot.matched = false;
                    // With the consumer now: held from the block until it comes back, and no
                    // longer one of the frames the driver has in hand.
                    hw.handed_on(self.channel, done.buffer)?;
                    return Ok(true);
                }
                // Not taken: the driver still holds it, and the module can have it again.
                slot.fence = None;
            }
            self.lost = self.lost.saturating_add(1);
            hw.give_back(self.channel, done.buffer, done.fence)?;
            return Ok(false);
        }
        self.lost = self.lost.saturating_add(1);
        if ready {
            // The consumer left while the block was writing its memory.
            self.give_up(done.buffer, frames);
        } else {
            self.settle(done.buffer, frames, hw)?;
        }
        Ok(false)
    }
}

impl Default for Relay {
    fn default() -> Self {
        Self::new(Channel::Image)
    }
}
