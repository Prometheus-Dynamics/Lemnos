//! The rp1-csi2 camera receiver as `camera.receiver/1`: the block's D-PHY, its CSI-2 host and one
//! DMA channel, delivering frames on the board's `frames` stream. It only receives: the sensor is
//! set up by its own driver, and the consumer asks this one for the link.
//!
//! Everything that touches the block happens in the kernel (`kernel/rs/rp1_csi2.rs`); this crate
//! configures it and watches it, through the node `/dev/lemnos-rp1-csi2-<device>`. A frame's bytes
//! never cross this crate, and it never names a memory address: the block writes each frame
//! straight into a buffer of the `frames` stream, the memory its consumer reads.
//!
//! How a frame gets there. The board declares the stream on this device with
//! `memory = "dma-buf"`, so each of its buffers is a dma-buf of its own. The module's stream is
//! made with no pool, and the driver hands the module the dma-buf of every `frames` buffer it
//! holds (`StreamEndpoint::buffer_handle`); the module pins it, checks its size and makes it that
//! buffer's memory. When the block finishes buffer *n* the driver publishes buffer *n* on
//! `frames`, and when the consumer gives *n* back the driver gives it back to the module. Before a
//! frame is published, and before a buffer goes back to the block, the module has been shown the
//! handle behind the driver's hold on that buffer, so what the consumer reads is what the block
//! wrote ([`relay`]).
//!
//! A consumer that leaves, and the next one. The stream's memory is made anew for each consumer.
//! The block is not stopped: the module keeps the old memory pinned for as long as the block may
//! be writing it, so nothing is ever written to freed memory, and frames finished into it are
//! dropped. Each buffer is given the new consumer's memory as soon as the block is done with it
//! (at once for a buffer the block isn't using). With no consumer no buffer has memory the driver
//! may use, and the block drops frames until one comes.
//!
//! What is refused. A `frames` stream whose buffers have no handles (plain shared memory, not
//! `memory = "dma-buf"`) is refused when the driver binds, with `NOT_SUPPORTED`: the stream says
//! what its buffers are before any consumer attaches (`StreamEndpoint::buffer_kind`), so the
//! device shows as failing to bind until the board file is fixed, and no frame is ever published
//! over memory the block didn't write. `start` without a `frames` stream on the device is
//! `NOT_FOUND`. Buffers smaller than a frame, or more than 64 of them, are `INVALID_ARGUMENT` at
//! `start` when a consumer is already attached, and otherwise show as degraded health once one
//! is.
//!
//! Provenance: ported from the dev branch (`crates/lemnos-drivers-pisp/src/device/csi2_module.rs`
//! and the receiver module); the kernel part keeps the stock driver's copyright and is GPL-2.0, as
//! is this driver's module.
//!
//! Settings come from the device's `config` in the board file:
//!
//! - `device`: the platform device name, whose `/dev/lemnos-rp1-csi2-<device>` node is opened. With
//!   only one receiver bound, this may be left out.
//! - `embedded_bytes`: the length of each embedded data line, a multiple of 16 from 16 to 65520.
//!   Read only when the board declares an `embedded` stream on the device (see below).
//!
//! The frame memory is the stream's, so its buffer count and size are the board file's
//! (`[devices.streams.frames]`: `buffers`, at most 64, and `buffer_bytes`, at least a frame).
//! `buffers` is 1 to 64 (`MAX_BUFFERS` in `relay.rs`; 0 or more than 64 is refused at `start`).
//! The receiver needs one buffer free to receive into, and holds one more while a frame is being
//! written, so the usable minimum is the number of frames a consumer holds at once plus two. A
//! consumer that holds every buffer stops frames arriving; the receiver then answers
//! `frame_starts` with `None` ("cannot say now"), so a sensor watching the count is not restarted
//! for it.
//!
//! The embedded data is a second stream on the same device, named `embedded` in the board file:
//! one buffer per line, the frame's sequence on it, the line taken on the block's second DMA
//! channel (CSI-2 data type 0x12, the image's virtual channel). A frame with no line publishes
//! nothing, and the sequence skips it. Its buffers are the board's, dma-bufs like `frames`'s.
//! Asked for only where the sensor sends embedded lines. Untested on a board.
//!
//! The module's stream is created by `start` and ends at `stop`. A recovery restart makes a new
//! module stream the same way (below); none of the module's state is kept across it, but the
//! frame sequence is (see "Frame sequence"). `start` opens the node, makes the module's stream,
//! gives it the buffers the driver holds, and starts the block from nothing.
//!
//! Frame starts. `frame_starts` reads the kernel's count of the block's frame starts since `start`,
//! with the time of the latest one (CLOCK_MONOTONIC). A start is counted when the block raises its
//! interrupt for it, whether or not a buffer was armed (then the frame is dropped), so a published
//! frame's sequence is the count at its start, less one, as the frame stream numbers it. A block
//! with no buffer address raises no interrupt, and such a start is in no count (measured on the
//! board: `testing/board-runs/D5.md`): the count is the sensor's starts only while every start
//! shows, so `counters().dropped` undercounts on hardware whenever no buffer is armed (the receiver
//! does not know the sensor's dynamic or on-demand frame period and cannot synthesize drops from
//! timestamp gaps). The count is unknown (`None`) before `start` and after `stop`, and while the
//! block has no buffer armed (every buffer held by the consumer, or none given yet): then the block
//! makes no frame start, the count cannot move, and a sensor watching it must not read that as the
//! sensor going quiet. The kernel module answers `valid = 0` then, and the count is read again once a buffer is
//! armed (`kernel/rs/rp1_csi2.rs`, `frame_starts`). A recovery restart makes a new module
//! stream, whose count begins again at zero, so a read lower than the one before means a restart.
//!
//! Frame sequence. A published frame's sequence only goes up, across a recovery restart too: the
//! restart carries on from the sequence of the next frame after the last one finished, so the
//! consumer sees a gap where the stall was and never a reset to zero. Only a fresh `start` after
//! `stop` numbers from zero again. The first frame after a restart is therefore numbered above the
//! last one delivered.
//!
//! A driver that is late. The module's ring keeps as many finished frames as the stream has buffers
//! (the next power of two), and the block does not wait for the driver. A driver that is not run
//! for longer than that many frame periods finds the oldest of them written over, or their buffers
//! used again. It held none of them, so they are dropped frames and nothing else: each is counted
//! in `counters().dropped` and shows as a gap in the sequence, the frames still on the ring are
//! published, and the receiver is not restarted. (It was restarted for this once: 250 ms and more
//! without frames, for being a few frames late.)
//!
//! Failures. While streaming, every millisecond the driver moves finished frames and returned
//! buffers, and every second it reads the module's state. A stream that has ended or faulted, or
//! a receiver that has stopped, starts recovery: the next ticks stop what's left, make a new
//! module stream and start again, with the delay between attempts doubling from
//! 250 ms and capped at 8 s, and clearing when one succeeds. The driver never gives up and never
//! turns itself off; `stop` is what ends it. While recovering, health is degraded and `start` is
//! refused with `BUSY`. A failed `start` or `stop` is reported to its caller, who retries it.
//! A node that answers `ENODEV` (its block was unbound) is dropped, and the next attempt opens
//! the path again, so the driver comes back once the block is bound again.
//!
//! Frame stop. While streaming, a frame that does not come is a failure too. The bound follows the
//! frame period the block reports: the receiver measures the interval between frame start times and
//! takes the longest of the last four, so a long exposure (which stretches the frame) raises the
//! bound with it. A stop is counted at the first one-second check after no frame has moved for
//! `max(4 x that measured period, 200 ms)`. Before two frames have given an interval the bound is
//! `max(4 x the mode's nominal period, 3 s)`: the first frame carries the exposure and readout, which
//! are not yet measured. The nominal period is width times height at the link's pixel rate, and it
//! leaves out blanking and exposure, so it is only the fallback. The judgement is made only while the
//! block has a buffer armed (`frame_starts` is `Some`): with every buffer held by the consumer no
//! frame can reach it, and that is no stop.
//!
//! Starvation by the consumer. The no-frame clock does not run while the driver holds no buffer of
//! the `frames` stream: every buffer is with the consumer (held, or published and not yet returned),
//! so the block is starved by its consumer, not stalled by the sensor. The clock starts when the
//! driver gets a buffer back, so a stall that begins while buffers are held is judged one bound
//! after one is released, and a stall with a buffer free is judged one bound after the last frame,
//! as before. While starved, health is degraded and names the count of buffers the consumer holds.
//! Starved for longer than [`held_bound_ns`] (the larger of [`HELD_BOUND_NS`], 1 s, and
//! [`HELD_PERIODS`] frame periods, measured, so a slow mode or a long exposure is no hold), it is a
//! stall of the consumer's: health is `Held` with the count, so the stream reads held by its
//! consumer (not retrying) and the device counts as held, not failed, and the figures say how many
//! buffers of how many, for how long, and the frames moved. The receiver is not restarted for it, since a restart cannot take back what the
//! consumer holds; the first buffer given back ends it. Unmeasured on a board.
//!
//! A stop restarts the receiver under the failure rule above, and health is failed with a reason
//! that names the stop. Unmeasured on a board.

mod hw;
pub mod relay;

#[cfg(test)]
mod tests;

use lemnos_contract_camera_isp::CameraIsp;
use lemnos_contract_camera_receiver::{
    CameraReceiver, Counters, FrameLayout, FrameStarts, Limits, LinkConfig, Packing,
};
use lemnos_core::{
    BufferHandle, CallerId, Config, ConfigError, Description, Dev, Figures, Health, Item, Key,
    Kind, Lifecycle, MethodId, RefusalKind, Reply, Result, ResumeRecord, Status, StreamHandle,
    driver,
};

use lemnos_hal::blocks::BufferKind;

pub use hw::{Channel, Finished, Hardware, InProgress, LinuxHardware, Settings, StartParams};
pub use lemnos_driver_rp1_csi2_sys as sys;
use relay::{MAX_BUFFERS, Relay};

const START: MethodId = MethodId {
    contract: 0,
    method: 5,
};
const STOP: MethodId = MethodId {
    contract: 0,
    method: 6,
};

/// Lowest per-lane link rate, Mbit/s.
pub const MIN_LINK_RATE_MBPS: u32 = 80;
/// Highest per-lane link rate, Mbit/s.
pub const MAX_LINK_RATE_MBPS: u32 = 1500;
/// The block's frame size limit in each direction, from the width and height it takes.
pub const MAX_DIMENSION: u32 = 0xffff;
/// A buffer's largest size (`LEMNOS_STREAM_MAX_BUFFER_BYTES`).
const MAX_FRAME_BYTES: u32 = 1 << 28;

/// First delay between recovery attempts.
const BACKOFF_FIRST_NS: u64 = 250_000_000;
/// How often the module's state is read while streaming.
const CHECK_NS: u64 = 1_000_000_000;
/// How often finished frames and returned buffers are looked for.
const POLL_NS: u64 = 1_000_000;
/// How long the driver may go without a tick while streaming, when the block's doorbell is there:
/// one frame period at 30 fps. A frame the doorbell failed to announce is found by the tick after
/// this, and counted (see [`Rp1Csi2::lost_wakes`]).
const FALLBACK_NS: u64 = 33_000_000;
/// The shortest no-frame bound, while armed: frame stop is judged after this much at least.
const FRAME_STOP_MIN_NS: u64 = 200_000_000;
/// Frame periods a stop waits for before it is judged.
const FRAME_STOP_PERIODS: u64 = 4;
/// Until two frames have given an interval, a stop waits this long: the first frame carries the
/// sensor's exposure and readout, which the driver has not measured yet (the same allowance the
/// `ov9782` driver gives the first frame after a restart).
const FIRST_FRAME_NS: u64 = 3_000_000_000;
/// The least the consumer may hold every buffer of the stream before the device reads held
/// (`Health::Held`): a stall, the consumer's to end. The bound is the larger of this and
/// [`HELD_PERIODS`] frame periods ([`held_bound_ns`]).
pub const HELD_BOUND_NS: u64 = 1_000_000_000;
/// Frame periods the consumer may hold every buffer for before the device reads held, when that
/// is longer than [`HELD_BOUND_NS`]: a slow mode or a long exposure is not taken for a hold.
pub const HELD_PERIODS: u64 = 4;
/// The stream the board declares on the device, and the name its consumer opens it by.
const STREAM: &str = "frames";
/// The stream of the embedded data, when the board declares one on the device.
const EMBEDDED: &str = "embedded";

/// Health reasons, one per count of buffers the consumer holds (`0` to `MAX_BUFFERS`). A reason is
/// a static text, so the count is written into one of these rather than formatted.
macro_rules! starved_reasons {
    ($($count:literal)*) => {
        [$(concat!(
            "the producer is waiting for buffers the consumer holds (", $count, " held): ",
            "no frame stop is counted while every buffer is out"
        ),)*]
    };
}
const STARVED: [&str; relay::MAX_BUFFERS + 1] = starved_reasons!(
    0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33
    34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64
);

/// Health reasons once the consumer has held every buffer past [`held_bound_ns`], one per count
/// it holds, as [`STARVED`].
macro_rules! held_reasons {
    ($($count:literal)*) => {
        [$(concat!(
            "the consumer holds every buffer of the stream (", $count, " held): ",
            "no frame can be made until it gives one back"
        ),)*]
    };
}
const HELD: [&str; relay::MAX_BUFFERS + 1] = held_reasons!(
    0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32 33
    34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63 64
);

/// The version of the resume record's layout: a record of another version is not restored.
const RESUME_VERSION: u8 = 1;
/// The bytes of a resume record (see [`Lifecycle::resume_record`]).
const RESUME_LEN: usize = 44;
/// The bytes of the link in a resume record: [`LinkConfig`] as `put_link` writes it.
const LINK_LEN: usize = 25;
const FLAG_CONFIGURED: u8 = 1 << 0;
const FLAG_STREAMING: u8 = 1 << 1;
const FLAG_OWNED: u8 = 1 << 2;

/// `flag` when `on`, else nothing.
const fn flag(on: bool, bit: u8) -> u8 {
    if on { bit } else { 0 }
}

/// Writes `link` into `out` (`LINK_LEN` bytes): lanes, virtual channel, data type, bit depth, the
/// clock flag, width, height, the pixel rate and the per-lane link rate, little-endian.
fn put_link(link: &LinkConfig, out: &mut [u8]) {
    out[0] = link.lanes;
    out[1] = link.virtual_channel;
    out[2] = link.data_type;
    out[3] = link.bit_depth;
    out[4] = u8::from(link.continuous_clock);
    out[5..9].copy_from_slice(&link.width.to_le_bytes());
    out[9..13].copy_from_slice(&link.height.to_le_bytes());
    out[13..21].copy_from_slice(&link.pixel_rate_hz.to_le_bytes());
    out[21..25].copy_from_slice(&link.link_rate_mbps.to_le_bytes());
}

/// What a resume record says, decoded: the inverse of `resume_record`.
struct Saved {
    link: Option<LinkConfig>,
    packing: Packing,
    streaming: bool,
    owner: Option<CallerId>,
    next_sequence: u64,
}

impl Saved {
    /// The record's values, or `None` for bytes that are not a record of this layout.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; RESUME_LEN] = bytes.try_into().ok()?;
        if bytes[0] != RESUME_VERSION {
            return None;
        }
        let flags = bytes[1];
        let le64 = |at: usize| {
            let mut word = [0; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(word)
        };
        let le32 = |at: usize| {
            let mut word = [0; 4];
            word.copy_from_slice(&bytes[at..at + 4]);
            u32::from_le_bytes(word)
        };
        let link = &bytes[18..18 + LINK_LEN];
        let packing = match bytes[43] {
            0 => Packing::Packed,
            1 => Packing::Unpacked16,
            _ => return None,
        };
        Some(Self {
            link: (flags & FLAG_CONFIGURED != 0).then(|| LinkConfig {
                lanes: link[0],
                virtual_channel: link[1],
                data_type: link[2],
                bit_depth: link[3],
                continuous_clock: link[4] != 0,
                width: le32(18 + 5),
                height: le32(18 + 9),
                pixel_rate_hz: le64(18 + 13),
                link_rate_mbps: le32(18 + 21),
            }),
            packing,
            streaming: flags & FLAG_STREAMING != 0,
            owner: (flags & FLAG_OWNED != 0).then(|| CallerId(le64(2))),
            next_sequence: le64(10),
        })
    }
}

/// Health while the kernel holds the receiver wedged: a stop it couldn't confirm, so the DMA may
/// still write into the buffers it had. They stay pinned, and START is refused, until the kernel sees
/// the DMA stop; it keeps looking, and so does the driver.
const WEDGED_CSI2: &str = "the receiver's last stop was not confirmed (no frame end after FORCE with a \
     frame in flight): its buffers stay pinned and START is refused until the kernel sees its DMA \
     stop (counts in the node's sysfs `dma`)";
const WEDGED_FE: &str = "the front end on this block did not stop: its buffers stay pinned and START \
     is refused on the block until the kernel sees it idle (counts in the node's sysfs `fe_dma`)";

/// Whether a part's DMA is wedged.
const fn wedged(part: &sys::DmaPart) -> bool {
    part.state == sys::DMA_WEDGED
}

/// Why START is refused while the block is wedged, with the kernel's counts.
fn wedge_words(dma: &sys::Dma) -> String {
    if wedged(&dma.csi2) {
        format!(
            "the receiver is wedged: its last stop was not confirmed (no frame end after FORCE within \
             {} us, with a frame in flight), so its DMA may still write; {} buffers ({} bytes) stay \
             pinned and START is refused until the kernel sees the DMA stop",
            dma.csi2.bound_us, dma.csi2.pinned, dma.csi2.pinned_bytes
        )
    } else {
        format!(
            "the front end on this block is wedged: it was not idle after its stop; {} buffers ({} \
             bytes) stay pinned and START is refused until the kernel sees it idle",
            dma.fe.pinned, dma.fe.pinned_bytes
        )
    }
}

/// The delay before recovery attempt `attempt` (from 0), doubling to the cap.
const fn backoff_ns(attempt: u32) -> u64 {
    BACKOFF_FIRST_NS << if attempt > 5 { 5 } else { attempt }
}

/// Where the driver is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Stopped,
    Streaming {
        /// When the next look at the module is due.
        next_check: Option<u64>,
    },
    Recovering {
        attempt: u32,
        /// When the next attempt is due; `None` until a tick has had the host's clock.
        due: Option<u64>,
    },
}

/// The rp1-csi2 camera receiver.
#[driver("rp1-csi2", provides = [CameraReceiver])]
pub struct Rp1Csi2 {
    /// Where frames go: the board's `frames` stream on this device.
    #[needs(optional, free)]
    frames: Option<StreamHandle>,
    /// The ISP the board feeds this receiver to (`link` on the receiver): the front end on a
    /// PiSP block. Resolved at bind, where the host checks it serves `camera.isp/1`.
    #[link]
    _isp: Option<Dev<dyn CameraIsp>>,
    /// Where the embedded data goes, when the board declares an `embedded` stream on the device.
    #[needs(optional, free)]
    embedded: Option<StreamHandle>,
    /// The bytes of each embedded line (`config.embedded_bytes`), with `embedded`.
    embedded_bytes: u32,
    hw: Box<dyn Hardware>,
    relay: Relay,
    embedded_relay: Relay,
    link: Option<LinkConfig>,
    packing: Packing,
    layout: Option<FrameLayout>,
    state: State,
    /// The caller of the call in progress, told by the host (`Lifecycle::caller`).
    caller: Option<CallerId>,
    /// The caller whose START started the receiver: its going away stops it (`caller_gone`).
    owner: Option<CallerId>,
    /// When the last tick asked to be called again. A tick at or after it is a deadline tick, not a
    /// wake of the doorbell.
    wake_at: Option<u64>,
    /// Frames the block finished that the driver has moved, on the image stream.
    frames_moved: u64,
    /// Frames a deadline tick found: the doorbell should have woken the driver for them. Counted,
    /// so a lost bell is visible.
    lost_wakes: u64,
    /// When a frame last moved while streaming, or the first tick after a start. `None` until then.
    last_frame_ns: Option<u64>,
    /// Set while recovering from a frame stop, so health names it.
    frame_stopped: bool,
    /// Since when the consumer has held every buffer of the stream, while it does.
    starved_since: Option<u64>,
    /// The consumer has held every buffer for longer than [`HELD_BOUND_NS`]: a stall of its own.
    held_up: bool,
    /// The clock at the last tick that looked at the holds, for the figures.
    holds_seen_ns: u64,
    /// When a frame last moved, on the host's clock (0 before the first).
    frame_moved_ns: u64,
    /// The frame times the block reports, for the measured frame period.
    clock: FrameClock,
    /// The block's DMA while the kernel holds it wedged (`None` when it isn't), and the looks for
    /// its end: their count and when the next is due.
    wedge: Option<sys::Dma>,
    wedge_attempt: u32,
    wedge_due: Option<u64>,
    /// Why the last call was refused, in words, for the host to take (`Lifecycle::refusal`).
    why: Option<String>,
}

/// The frame intervals of the last few frames, from the frame start times the block reports. The
/// period is measured, not read from the mode: a long exposure stretches the frame (VTS), so the
/// real period can be far longer than the mode's nominal one.
#[derive(Debug, Clone, Copy, Default)]
struct FrameClock {
    last: Option<u64>,
    intervals: [u64; 4],
    next: usize,
}

impl FrameClock {
    /// One frame at `at_ns`. A frame that is not later than the last gives no interval.
    fn frame(&mut self, at_ns: u64) {
        if let Some(prev) = self.last.filter(|prev| at_ns > *prev) {
            self.intervals[self.next] = at_ns - prev;
            self.next = (self.next + 1) % self.intervals.len();
        }
        self.last = Some(at_ns);
    }

    /// The longest of the last four intervals, or `None` before any frame pair has given one.
    /// The longest, so one short interval (a burst) cannot shorten the bound.
    fn period(&self) -> Option<u64> {
        let longest = self.intervals.iter().copied().max().unwrap_or(0);
        (longest > 0).then_some(longest)
    }
}

/// The frame period of the configured mode, from its active picture (width times height at the
/// pixel rate). A nominal figure: it leaves out blanking and any exposure stretch.
fn nominal_period_ns(link: &LinkConfig) -> Option<u64> {
    if link.pixel_rate_hz == 0 {
        return None;
    }
    let period = u128::from(link.width) * u128::from(link.height) * 1_000_000_000
        / u128::from(link.pixel_rate_hz);
    u64::try_from(period).ok()
}

/// The no-frame bound: `max(4 x the measured frame period, 200 ms)`. Before a period is measured
/// it is `max(4 x the nominal period, 3 s)`, so a slow start is not a stop.
fn frame_stop_bound_ns(link: &LinkConfig, period: Option<u64>) -> Option<u64> {
    match period {
        Some(period) => Some(
            period
                .saturating_mul(FRAME_STOP_PERIODS)
                .max(FRAME_STOP_MIN_NS),
        ),
        None => {
            let nominal = nominal_period_ns(link)?.saturating_mul(FRAME_STOP_PERIODS);
            Some(nominal.max(FIRST_FRAME_NS))
        }
    }
}

/// How long the consumer may hold every buffer before the device reads held: the larger of
/// [`HELD_BOUND_NS`] and [`HELD_PERIODS`] frame periods, measured ([`FrameClock::period`], the
/// longest of the last intervals, so a long exposure counts) or, before two frames, the mode's
/// nominal one.
#[must_use]
fn held_bound_ns(link: Option<&LinkConfig>, period: Option<u64>) -> u64 {
    period
        .or_else(|| link.and_then(nominal_period_ns))
        .map_or(HELD_BOUND_NS, |period| {
            period.saturating_mul(HELD_PERIODS).max(HELD_BOUND_NS)
        })
}

/// The smallest ring holding `buffers` frames, a power of two.
const fn frame_slots_for(buffers: u32) -> u32 {
    buffers.next_power_of_two()
}

/// The bytes one packed frame of `width` x `height` at `bit_depth` takes in the receiver's buffer:
/// the receiver's own layout, so a board's `buffer_bytes` for `frames` is checked by the same rule.
/// `None` where the receiver would refuse the frame.
#[must_use]
pub fn packed_frame_bytes(width: u32, height: u32, bit_depth: u8) -> Option<u32> {
    let link = LinkConfig {
        bit_depth,
        width,
        height,
        ..LinkConfig::default()
    };
    layout(&link, Packing::Packed).ok().map(|frame| frame.size)
}

/// How a frame is laid out, from the link and the packing asked for. Sizes are checked here and,
/// again and independently, in the kernel against the buffer.
fn layout(link: &LinkConfig, packing: Packing) -> Result<FrameLayout> {
    let depth = u32::from(link.bit_depth);
    if !matches!(link.bit_depth, 8 | 10 | 12 | 14 | 16) {
        return Err(Status::INVALID_ARGUMENT);
    }
    if packing == Packing::Unpacked16 && !matches!(link.bit_depth, 10 | 12 | 14) {
        return Err(Status::INVALID_ARGUMENT);
    }
    let width = u64::from(link.width);
    let line_bytes = match packing {
        Packing::Packed => width
            .checked_mul(u64::from(depth))
            .ok_or(Status::INVALID_ARGUMENT)?
            .div_ceil(8),
        Packing::Unpacked16 => width.checked_mul(2).ok_or(Status::INVALID_ARGUMENT)?,
    };
    let stride = line_bytes.checked_add(15).ok_or(Status::INVALID_ARGUMENT)? & !15;
    let size = stride
        .checked_mul(u64::from(link.height))
        .ok_or(Status::INVALID_ARGUMENT)?;
    if size > u64::from(MAX_FRAME_BYTES) {
        return Err(Status::INVALID_ARGUMENT);
    }
    Ok(FrameLayout {
        width: link.width,
        height: link.height,
        bit_depth: link.bit_depth,
        packing,
        stride: u32::try_from(stride).map_err(|_| Status::INVALID_ARGUMENT)?,
        size: u32::try_from(size).map_err(|_| Status::INVALID_ARGUMENT)?,
    })
}

/// `NOT_SUPPORTED` for a stream whose buffers have no handles: there is nothing to give the
/// block. The stream knows from the board file, with or without a consumer.
/// The refusal for a frame stream whose memory is not a dma-buf: the block writes only into one.
fn plain_memory(cfg: &Config<'_>, status: Status) -> Status {
    cfg.refuse(
        status,
        RefusalKind::Failed,
        format_args!("a frame stream is plain memory, and the block writes only into a dma-buf"),
    )
}

/// The refusal for a block that `present` refused: absent when its node is not there, failed when
/// the node is there and does not answer.
fn refuse_missing(cfg: &Config<'_>, status: Status, what: &str) -> Status {
    if matches!(status, Status::NO_DEVICE | Status::NOT_FOUND) {
        cfg.refuse(
            status,
            RefusalKind::Absent,
            format_args!("no receiver node {what}"),
        )
    } else {
        cfg.refuse(
            status,
            RefusalKind::Failed,
            format_args!("receiver node {what} does not answer"),
        )
    }
}

fn handles_only(frames: &relay::Frames) -> Result<()> {
    if frames.buffer_kind() == BufferKind::Handles {
        Ok(())
    } else {
        Err(Status::NOT_SUPPORTED)
    }
}

/// Every setting the driver reads. Both are optional: `embedded_bytes` is needed only when the
/// embedded-data stream is wired, which only the board's needs say, so that case stays at bind.
const KEYS: &[Key] = &[
    Key::optional("device", Kind::Str),
    Key::optional("embedded_bytes", Kind::Int),
];

impl Lifecycle for Rp1Csi2 {
    type Needs = Rp1Csi2Needs;
    const TICKS: bool = true;
    // The host says who is calling, so a caller that goes away can stop the receiver it started.
    const TRACKS_CALLERS: bool = true;

    fn caller(&mut self, caller: CallerId) {
        self.caller = Some(caller);
    }

    /// While the consumer holds every buffer: how many it holds of how many, for how long, and
    /// the frames moved since the start.
    fn figures(&self) -> Figures {
        match self.starved_since {
            Some(since) if matches!(self.state, State::Streaming { .. }) => Figures::NONE
                .with("consumer_held", i64::from(self.relay.consumer_held()))
                .with("buffers", i64::from(self.relay.buffers()))
                .with(
                    "held_ms",
                    i64::try_from(self.holds_seen_ns.saturating_sub(since) / 1_000_000)
                        .unwrap_or(i64::MAX),
                )
                .with(
                    "frames",
                    i64::try_from(self.frames_moved).unwrap_or(i64::MAX),
                ),
            _ => Figures::NONE,
        }
    }

    /// The state (0 stopped, 1 streaming, 2 recovering), the buffers the consumer holds, the
    /// frames moved since the start, and how long before the last tick a frame last moved.
    fn diagnostics(&self) -> Figures {
        let state = match self.state {
            State::Stopped => 0,
            State::Streaming { .. } => 1,
            State::Recovering { .. } => 2,
        };
        Figures::NONE
            .with("state", state)
            .with("consumer_held", i64::from(self.relay.consumer_held()))
            .with(
                "frames",
                i64::try_from(self.frames_moved).unwrap_or(i64::MAX),
            )
            .with(
                "since_frame_ms",
                i64::try_from(self.holds_seen_ns.saturating_sub(self.frame_moved_ns) / 1_000_000)
                    .unwrap_or(i64::MAX),
            )
    }

    fn refusal(&mut self, _status: Status, words: &mut Reply<'_>) {
        if let Some(why) = self.why.take() {
            lemnos_core::say(words, &why);
        }
    }

    fn caller_gone(&mut self, caller: CallerId) {
        if self.owner == Some(caller) {
            self.owner = None;
            let _ = CameraReceiver::stop(self);
        }
    }

    /// What a rebind keeps: the link and packing the receiver was configured with, whether it was
    /// streaming and whose START it was, and where its frame sequence had got to. Read from the
    /// driver's own fields: the block is not asked, since the instance may have lost it.
    fn resume_record(&self) -> Option<ResumeRecord> {
        let mut out = [0; RESUME_LEN];
        out[0] = RESUME_VERSION;
        out[1] = flag(self.link.is_some(), FLAG_CONFIGURED)
            | flag(self.state != State::Stopped, FLAG_STREAMING)
            | flag(self.owner.is_some(), FLAG_OWNED);
        out[2..10].copy_from_slice(&self.owner.map_or(0, |owner| owner.0).to_le_bytes());
        out[10..18].copy_from_slice(&self.relay.next_sequence().to_le_bytes());
        if let Some(link) = self.link {
            put_link(&link, &mut out[18..43]);
        }
        out[43] = self.packing as u8;
        ResumeRecord::new(&out)
    }

    /// Restores what [`Lifecycle::resume_record`] kept, on a freshly bound receiver: the same
    /// configuration through `configure`, and, when it was streaming, `start` again with the same
    /// owner. The frame numbering continues from the record. A record that does not decode, or a
    /// block that refuses the configuration or the start now, is a fresh start: `false`, with the
    /// receiver left unconfigured and stopped.
    fn resume(&mut self, record: &ResumeRecord) -> bool {
        let Some(saved) = Saved::decode(record.bytes()) else {
            return false;
        };
        if self.state != State::Stopped || self.link.is_some() {
            return false;
        }
        match saved.link {
            Some(link) => {
                if CameraReceiver::configure(self, link, saved.packing).is_err() {
                    return false;
                }
                if saved.streaming {
                    if CameraReceiver::start(self).is_err() {
                        let _ = CameraReceiver::stop(self);
                        self.link = None;
                        self.layout = None;
                        return false;
                    }
                    // `start` takes the caller in the call, and there is none here: the owner
                    // is the one the record names.
                    self.owner = saved.owner;
                }
            }
            None if saved.streaming => return false,
            None => {}
        }
        self.relay.continue_sequence(saved.next_sequence);
        self.embedded_relay.continue_sequence(saved.next_sequence);
        true
    }

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        hw::Settings::new(cfg.str("device"))
            .map_err(|_| ConfigError::new("device", "must be a name with no '/' or NUL"))?;
        if let Some(bytes) = cfg.int("embedded_bytes") {
            u32::try_from(bytes)
                .map_err(|_| ConfigError::new("embedded_bytes", "must be 0 to 4294967295"))?;
        }
        Ok(())
    }

    fn start(needs: Rp1Csi2Needs, cfg: &Config<'_>) -> Result<Self> {
        let settings = hw::Settings::new(cfg.str("device"))?;
        // The block writes a frame only into a dma-buf: known now, before any consumer comes.
        if let Some(frames) = needs.frames.as_ref() {
            handles_only(&**frames).map_err(|status| plain_memory(cfg, status))?;
        }
        let embedded_bytes = match needs.embedded.is_some() {
            true => {
                if let Some(frames) = needs.embedded.as_ref() {
                    handles_only(&**frames).map_err(|status| plain_memory(cfg, status))?;
                }
                cfg.int("embedded_bytes")
                    .and_then(|bytes| u32::try_from(bytes).ok())
                    .ok_or(Status::INVALID_ARGUMENT)?
            }
            false => 0,
        };
        // The block must be there and answer now: a bind that starts without it would report
        // running with nothing behind it. Refused, it is retried like any bind that fails.
        let label = settings.label();
        let mut linux = LinuxHardware::new(settings);
        linux
            .present()
            .map_err(|status| refuse_missing(cfg, status, &label))?;
        let hw: Box<dyn Hardware> = Box::new(linux);
        let mut driver = Self::with_hardware(hw, needs.frames);
        driver._isp = needs._isp;
        Ok(match needs.embedded {
            Some(embedded) => driver.with_embedded(embedded, embedded_bytes),
            None => driver,
        })
    }

    fn wait_fd(&self) -> Option<BufferHandle<'_>> {
        self.hw.doorbell().map(BufferHandle::from)
    }

    fn describe(&self, out: &mut Description) {
        out.add(Item::action("start", START));
        out.add(Item::action("stop", STOP));
    }

    fn health(&self) -> Health {
        if let Some(dma) = &self.wedge {
            return Health::Failed(if wedged(&dma.csi2) {
                WEDGED_CSI2
            } else {
                WEDGED_FE
            });
        }
        match self.state {
            State::Recovering { .. } if self.frame_stopped => Health::Failed(
                "no frame arrived within the bound for the configured mode while buffers were armed: \
                 restarting the receiver",
            ),
            State::Recovering { .. } => {
                Health::Failed("the receiver stopped while streaming: restarting it")
            }
            State::Streaming { .. } if self.relay.refused() => Health::Degraded(
                "the frames stream's buffers are not memory the block can take \
                 (smaller than a frame?): no frame can reach its consumer",
            ),
            State::Streaming { .. } if self.held_up => Health::Held(
                HELD[self.relay.consumer_held().min(relay::MAX_BUFFERS as u32) as usize],
            ),
            State::Streaming { .. } if self.starved() => Health::Degraded(
                STARVED[self.relay.consumer_held().min(relay::MAX_BUFFERS as u32) as usize],
            ),
            _ => Health::Ok,
        }
    }

    /// Moves frames and buffers and looks at the module when streaming, and runs a due
    /// recovery attempt. Returns when next.
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        match self.state {
            State::Stopped => self.wedge_tick(now_ns),
            State::Streaming { next_check } => {
                let due = next_check.is_some_and(|at| now_ns >= at);
                // A tick at or after the time the last one asked for came from its deadline: no
                // wake of the doorbell brought it, so whatever it finds is a lost bell.
                let at_deadline = self.wake_at.is_some_and(|at| now_ns >= at);
                let moved = self.frames_moved;
                if self.pump().is_err() || (due && self.hw.check().is_err()) {
                    self.state = State::Recovering {
                        attempt: 0,
                        due: None,
                    };
                    return self.tick(now_ns);
                }
                self.watch_holds(now_ns);
                if self.frames_moved != moved {
                    self.frame_moved_ns = now_ns;
                }
                if self.frames_moved != moved || self.last_frame_ns.is_none() || self.starved() {
                    // Starved by the consumer's holds: no frame is due, so the clock is held at
                    // now, and a stall is judged one bound after a buffer comes back.
                    self.last_frame_ns = Some(now_ns);
                }
                if due && self.frame_stop_judged(now_ns) {
                    self.frame_stopped = true;
                    self.state = State::Recovering {
                        attempt: 0,
                        due: None,
                    };
                    return self.tick(now_ns);
                }
                let check_at = match next_check {
                    Some(at) if !due => at,
                    _ => now_ns.saturating_add(CHECK_NS),
                };
                self.state = State::Streaming {
                    next_check: Some(check_at),
                };
                if at_deadline {
                    self.lost_wakes = self
                        .lost_wakes
                        .saturating_add(self.frames_moved.saturating_sub(moved));
                }
                let period = if self.hw.doorbell().is_some() {
                    FALLBACK_NS
                } else {
                    POLL_NS
                };
                let next = now_ns.saturating_add(period).min(check_at);
                self.wake_at = Some(next);
                Some(next)
            }
            State::Recovering { attempt, due: None } => {
                let at = now_ns.saturating_add(backoff_ns(attempt));
                self.state = State::Recovering {
                    attempt,
                    due: Some(at),
                };
                Some(at)
            }
            State::Recovering { due: Some(at), .. } if now_ns < at => Some(at),
            State::Recovering { attempt, .. } => match self.restart() {
                Ok(()) => {
                    self.frame_stopped = false;
                    self.starved_since = None;
                    self.held_up = false;
                    self.last_frame_ns = Some(now_ns);
                    // A restart is a new stream: its first interval is not the gap across the stop.
                    self.clock = FrameClock::default();
                    self.state = State::Streaming {
                        next_check: Some(now_ns.saturating_add(CHECK_NS)),
                    };
                    Some(now_ns.saturating_add(POLL_NS))
                }
                Err(_) => {
                    let attempt = attempt.saturating_add(1);
                    let at = now_ns.saturating_add(backoff_ns(attempt));
                    self.state = State::Recovering {
                        attempt,
                        due: Some(at),
                    };
                    Some(at)
                }
            },
        }
    }
}

impl Rp1Csi2 {
    /// Reads the block's DMA: wedged or not. An unreadable answer keeps what was known.
    fn look_at_dma(&mut self) {
        match self.hw.dma() {
            Ok(Some(dma)) if wedged(&dma.csi2) || wedged(&dma.fe) => {
                if self.wedge.is_none() {
                    self.wedge_attempt = 0;
                    self.wedge_due = None;
                }
                self.wedge = Some(dma);
            }
            Ok(_) => {
                self.wedge = None;
                self.wedge_due = None;
            }
            Err(_) => {}
        }
    }

    /// Stopped and wedged: looks at the block on the backoff until the kernel has seen the DMA stop,
    /// so health says when it has. Nothing to do otherwise.
    fn wedge_tick(&mut self, now_ns: u64) -> Option<u64> {
        self.wedge?;
        match self.wedge_due {
            Some(at) if now_ns < at => return Some(at),
            Some(_) => {
                self.look_at_dma();
                self.wedge?;
                self.wedge_attempt = self.wedge_attempt.saturating_add(1);
            }
            None => {}
        }
        let at = now_ns.saturating_add(backoff_ns(self.wedge_attempt));
        self.wedge_due = Some(at);
        Some(at)
    }

    /// Times how long the consumer has held every buffer: past [`held_bound_ns`] the stream is
    /// stalled by its consumer (`held_up`), until a buffer comes back. Reads no hardware.
    fn watch_holds(&mut self, now_ns: u64) {
        self.holds_seen_ns = now_ns;
        if !self.starved() {
            self.starved_since = None;
            self.held_up = false;
            return;
        }
        let since = *self.starved_since.get_or_insert(now_ns);
        let bound = held_bound_ns(self.link.as_ref(), self.clock.period());
        self.held_up = now_ns.saturating_sub(since) > bound;
    }

    /// Whether the driver is waiting on the consumer: the stream has buffers and holds none of
    /// them, so no frame can reach the block while the consumer keeps what it has.
    fn starved(&self) -> bool {
        self.frames.is_some() && self.relay.buffers() > 0 && self.relay.producer_held() == 0
    }

    /// A recovery restart: the sequence goes on from where it was, then the module's stream is
    /// made again (`begin`). Only a recovery does this; a fresh `start` begins its numbering again.
    fn restart(&mut self) -> Result<()> {
        self.carry_sequences();
        self.begin()
    }

    /// Carries each stream's frame sequence on from the next one, so the numbering the consumer
    /// sees goes up across the restart whatever the new module stream numbers its frames from.
    fn carry_sequences(&mut self) {
        let next = self.relay.next_sequence();
        self.relay.continue_sequence(next);
        let next = self.embedded_relay.next_sequence();
        self.embedded_relay.continue_sequence(next);
    }

    /// Whether no frame has moved for the bound of the configured mode, while the block has a
    /// buffer armed. Asks the block's count only past the bound, so a streaming tick costs nothing
    /// extra. An unknown count (`None`, or an error) is no judgement.
    fn frame_stop_judged(&mut self, now_ns: u64) -> bool {
        let (Some(link), Some(since)) = (self.link, self.last_frame_ns) else {
            return false;
        };
        let Some(bound) = frame_stop_bound_ns(&link, self.clock.period()) else {
            return false;
        };
        if now_ns.saturating_sub(since) <= bound {
            return false;
        }
        matches!(self.hw.frame_starts(), Ok(Some(_)))
    }

    /// A driver over `hw`, for a simulated board or a test.
    #[must_use]
    pub fn with_hardware(hw: Box<dyn Hardware>, frames: Option<StreamHandle>) -> Self {
        Self {
            frames,
            _isp: None,
            embedded: None,
            embedded_bytes: 0,
            hw,
            relay: Relay::new(Channel::Image),
            embedded_relay: Relay::new(Channel::Embedded),
            link: None,
            packing: Packing::Packed,
            layout: None,
            state: State::Stopped,
            caller: None,
            owner: None,
            wake_at: None,
            frames_moved: 0,
            lost_wakes: 0,
            last_frame_ns: None,
            frame_stopped: false,
            starved_since: None,
            held_up: false,
            holds_seen_ns: 0,
            frame_moved_ns: 0,
            clock: FrameClock::default(),
            wedge: None,
            wedge_attempt: 0,
            wedge_due: None,
            why: None,
        }
    }

    /// Frames a deadline tick found, since the driver was made: a wake the doorbell should have
    /// made. Zero while the doorbell works.
    #[must_use]
    pub fn lost_wakes(&self) -> u64 {
        self.lost_wakes
    }

    /// Gives the receiver its `embedded` stream and the bytes of each embedded line. Without
    /// one, the receiver captures no embedded data.
    #[must_use]
    pub fn with_embedded(mut self, embedded: StreamHandle, bytes: u32) -> Self {
        self.embedded = Some(embedded);
        self.embedded_bytes = bytes;
        self
    }

    /// Finished frames out to the stream, returned buffers back to the block, and each buffer
    /// the driver holds matched to the memory behind it. An error means the module's stream is
    /// over. The embedded data is moved the same way, on its own stream.
    fn pump(&mut self) -> Result<()> {
        if let Some(embedded) = self.embedded.as_mut() {
            while let Some(done) = self.hw.next_frame(Channel::Embedded)? {
                self.embedded_relay
                    .finished(&done, &mut **embedded, &mut *self.hw)?;
            }
            self.embedded_relay.sweep(&mut **embedded);
            self.embedded_relay.take(&mut **embedded, &mut *self.hw)?;
        }
        let Some(frames) = self.frames.as_mut() else {
            return Ok(());
        };
        while let Some(done) = self.hw.next_frame(Channel::Image)? {
            self.frames_moved += 1;
            self.clock.frame(done.timestamp_ns);
            self.relay.finished(&done, &mut **frames, &mut *self.hw)?;
        }
        // The frame in progress, after the finished ones: a start whose frame already came is
        // passed over. A read that fails says nothing about the stream: the next pump reads again.
        if let Ok(Some(now)) = self.hw.in_progress() {
            self.relay.started(&now, &mut **frames);
        }
        self.relay.sweep(&mut **frames);
        self.relay.take(&mut **frames, &mut *self.hw)
    }

    /// Stops the block, then starts it again as configured: a new module stream, given the
    /// memory of every `frames` buffer the driver holds before the block is started. Takes the
    /// configured link and layout: called with both set.
    fn begin(&mut self) -> Result<()> {
        let (link, layout) = match (self.link, self.layout) {
            (Some(link), Some(layout)) => (link, layout),
            _ => return Err(Status::INVALID_ARGUMENT),
        };
        let Some(frames) = self.frames.as_ref() else {
            // Nowhere for a frame to go.
            return Err(Status::NOT_FOUND);
        };
        handles_only(&**frames)?;
        let buffers = frames.buffer_count();
        if buffers == 0 || buffers as usize > MAX_BUFFERS {
            return Err(Status::INVALID_ARGUMENT);
        }
        let (embedded_buffers, embedded_bytes) = match self.embedded.as_ref() {
            None => (0, 0),
            Some(embedded) => {
                handles_only(&**embedded)?;
                let count = embedded.buffer_count();
                let bytes = self.embedded_bytes;
                if count == 0
                    || count as usize > MAX_BUFFERS
                    || bytes == 0
                    || bytes > sys::EMBEDDED_MAX
                    || !bytes.is_multiple_of(16)
                {
                    return Err(Status::INVALID_ARGUMENT);
                }
                (count, bytes)
            }
        };
        // Whatever was running ends first; a failure here is not a reason to not try the start.
        // A frame announced at its start and not finished never will be: the consumer is told.
        if let Some(frames) = self.frames.as_mut() {
            self.relay.abandon_open(&mut **frames);
        }
        let _ = self.hw.stop();
        // A stop the kernel couldn't confirm wedges the block: then the start is refused, and why.
        self.look_at_dma();
        let Some(frames) = self.frames.as_mut() else {
            return Err(Status::NOT_FOUND);
        };
        self.hw.make(&hw::StartParams {
            embedded_buffers,
            embedded_frame_slots: if embedded_buffers == 0 {
                0
            } else {
                frame_slots_for(embedded_buffers)
            },
            embedded_bytes,
            lanes: u32::from(link.lanes),
            mbps: link.link_rate_mbps,
            vc: u32::from(link.virtual_channel),
            data_type: u32::from(link.data_type),
            width: link.width,
            height: link.height,
            stride: layout.stride,
            size: layout.size,
            unpack16: self.packing == Packing::Unpacked16,
            buffers,
            frame_slots: frame_slots_for(buffers),
        })?;
        self.relay.restart(buffers);
        self.embedded_relay.restart(embedded_buffers);
        let ready = match self.relay.settle_all(&mut **frames, &mut *self.hw) {
            Ok(()) => self.relay.take(&mut **frames, &mut *self.hw),
            Err(status) => Err(status),
        };
        let refusal = if self.relay.no_handles() {
            // A consumer is attached to plain shared memory: the block can't be given it.
            Err(Status::NOT_SUPPORTED)
        } else if self.relay.refused() {
            Err(Status::INVALID_ARGUMENT)
        } else {
            ready
        };
        let embedded_ready = match self.embedded.as_mut() {
            None => Ok(()),
            Some(embedded) => match self
                .embedded_relay
                .settle_all(&mut **embedded, &mut *self.hw)
            {
                Ok(()) => self.embedded_relay.take(&mut **embedded, &mut *self.hw),
                Err(status) => Err(status),
            },
        };
        let embedded_refusal = if self.embedded.is_none() {
            Ok(())
        } else if self.embedded_relay.no_handles() {
            Err(Status::NOT_SUPPORTED)
        } else if self.embedded_relay.refused() {
            Err(Status::INVALID_ARGUMENT)
        } else {
            embedded_ready
        };
        let refusal = refusal.and(embedded_refusal);
        if let Err(status) = refusal.and_then(|()| self.hw.go()) {
            let _ = self.hw.stop();
            return Err(status);
        }
        Ok(())
    }
}

impl CameraReceiver for Rp1Csi2 {
    fn limits(&mut self) -> Result<Limits> {
        Ok(Limits {
            max_lanes: self.hw.max_lanes()?,
            max_link_rate_mbps: MAX_LINK_RATE_MBPS,
            max_width: MAX_DIMENSION,
            max_height: MAX_DIMENSION,
        })
    }

    fn configure(&mut self, link: LinkConfig, packing: Packing) -> Result<FrameLayout> {
        if self.state != State::Stopped {
            return Err(Status::BUSY);
        }
        let max_lanes = self.hw.max_lanes()?;
        if link.lanes == 0 || link.lanes > max_lanes || link.virtual_channel > 3 {
            return Err(Status::INVALID_ARGUMENT);
        }
        if !(1..=63).contains(&link.data_type)
            || !(MIN_LINK_RATE_MBPS..=MAX_LINK_RATE_MBPS).contains(&link.link_rate_mbps)
            || link.width == 0
            || link.width > MAX_DIMENSION
            || link.height == 0
            || link.height > MAX_DIMENSION
        {
            return Err(Status::INVALID_ARGUMENT);
        }
        let layout = layout(&link, packing)?;
        self.link = Some(link);
        self.packing = packing;
        self.layout = Some(layout);
        Ok(layout)
    }

    fn link(&mut self) -> Result<Option<LinkConfig>> {
        Ok(self.link)
    }

    fn frame_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        if self.frames.is_none() {
            return Err(Status::NOT_FOUND);
        }
        let name = STREAM.as_bytes();
        if into.len() < name.len() {
            return Err(Status::BUFFER_TOO_SMALL);
        }
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }

    fn start(&mut self) -> Result<()> {
        if self.link.is_none() {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.state != State::Stopped {
            return Err(Status::BUSY);
        }
        // Whoever starts the receiver owns it until it stops, even if the start then fails.
        self.owner = self.caller;
        self.why = None;
        if let Err(status) = self.begin() {
            if let Some(dma) = &self.wedge {
                self.why = Some(wedge_words(dma));
            }
            return Err(status);
        }
        self.state = State::Streaming { next_check: None };
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        // Stop means stop, whatever the driver was doing. Recovery is over either way.
        self.owner = None;
        self.state = State::Stopped;
        self.last_frame_ns = None;
        self.frame_stopped = false;
        self.starved_since = None;
        self.held_up = false;
        self.clock = FrameClock::default();
        if let Some(frames) = self.frames.as_mut() {
            self.relay.abandon_open(&mut **frames);
        }
        let stopped = self.hw.stop();
        self.look_at_dma();
        stopped
    }

    fn counters(&mut self) -> Result<Counters> {
        let mut counters = self.hw.counters()?;
        // Finished by the block, but into memory nobody was reading by then.
        counters.dropped = counters.dropped.saturating_add(self.relay.lost());
        Ok(counters)
    }

    /// No ISP takes this driver's frames in hardware: the block's DMA channel writes them to
    /// memory, and the frame stream is where they go. (The front end, which is a receiver and
    /// an ISP in one, is `drivers/pisp`.) Which device takes them next is the board's `link`.
    fn feeds(&mut self, _into: &mut [u8]) -> Result<usize> {
        Ok(0)
    }

    /// The frame starts the block has counted since `start`, as the kernel's count: `None` before
    /// `start` and after `stop`, where nothing is counted and nothing is zero. Counted in the
    /// kernel (`LEMNOS_RP1_CSI2_IOC_FRAME_STARTS`), so a read is the block's own count. Also `None`
    /// while no buffer is armed (the kernel's `valid` is 0): the block makes no frame start then.
    fn frame_starts(&mut self) -> Result<Option<FrameStarts>> {
        if self.state == State::Stopped {
            return Ok(None);
        }
        self.hw.frame_starts()
    }

    /// The name of the stream the embedded data goes to: `embedded`, when the board declares
    /// one on the device. One buffer per frame, carrying that frame's sequence, on the image's
    /// virtual channel with data type 0x12 (`kernel/rs/rp1_csi2.rs`). 0 when none.
    fn embedded_stream(&mut self, into: &mut [u8]) -> Result<usize> {
        if self.embedded.is_none() {
            return Ok(0);
        }
        let name = EMBEDDED.as_bytes();
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }

    /// Unknown: the module knows the block, not which sensor the board wires to it. A link the
    /// board names is confirmed by the sensor's side only where the kernel names that sensor.
    fn source(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn layout(&mut self) -> Result<Option<FrameLayout>> {
        Ok(self.layout)
    }

    fn inputs(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn input(&mut self) -> Result<u32> {
        Err(Status::NOT_SUPPORTED)
    }
}
