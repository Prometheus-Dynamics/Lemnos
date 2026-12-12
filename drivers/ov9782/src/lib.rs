//! The OV9782 colour global-shutter image sensor on I2C, served as `camera.sensor/1`.
//!
//! Settings come from the device's `config` in the board file:
//!
//! - `address`: the 7-bit I2C address, default `0x60`.
//! - `continuous_clock`: the CSI-2 clock lane runs between lines as well, default false (the lane
//!   is gated, which needs a longer line).
//!
//! The driver only speaks to the sensor's registers. Power, the 24 MHz input clock and the reset
//! line are the board's. Binding reads the chip ID once and writes nothing: a sensor that does not
//! acknowledge its address is absent, and one that answers another ID is failed. Either refuses
//! the bind, which the host retries under the failure rule, so a sensor whose supply comes up later
//! binds on a later retry. Nothing is kept across a restart: each `start` writes the whole
//! configuration from the sensor's reset defaults upward.
//!
//! Power-up and software reset. The first `start` after the driver is created does not touch the
//! bus. It answers at once, in `PowerUp`, and the first chip-ID read is made by the first tick at
//! least [`POWER_UP_NS`] later. The datasheet's power-up timing puts the first SCCB transaction at
//! least 1 ms after the supplies are up (t2), at least 5 ms after the reset line rises (t3), and
//! after 8192 XVCLK cycles (about 0.34 ms at 24 MHz). The board's power switch is started before
//! the sensor, so the delay runs from the sensor's own start, which comes after the supplies rise.
//! Every start, mode switch, resume and recovery writes a software reset (`0x0103 = 0x01`) from
//! standby and waits [`SOFT_RESET_NS`] (5 ms) on ticks before programming the mode registers, so
//! no stale analog or BLC state carries across mode switches or wedged-silicon recoveries. A chip
//! that does not answer then is recovered with the backoff below, as any bus fault is.
//!
//! Modes are one table (`chip::MODES`): 1280x800, 1280x720 and a 2x2-subsampled 640x400, each at RAW10
//! and RAW8. A mode's array crop is reported as `Mode::crop`; the contract has no way to change a
//! crop at runtime, so a different crop is a different row of that table.
//!
//! Exposure is in sixteenths of a line (the sensor's register format). `set_controls` writes at
//! once with no group hold; `post_values` writes the same registers inside a group hold (group 0,
//! launched at the next vertical blanking) so they take effect together. Values are checked
//! clamped to the selected mode's limits before anything is written, including an exposure already
//! held against a shortened frame: a value outside the limits is applied at the nearest limit, and
//! `in_force` reports the applied values and which controls were clamped (`InForce::clamped`).
//!
//! Timing. `post_values` writes the exposure, gain and frame length in one group, and the group is
//! launched at the next vertical blanking. A group whose launch completes during frame `F` is
//! latched at the start of frame `F + 1` and shows on frame `F + 2`: all three controls have a
//! delay of 2 in every mode, so they show together (see `contracts/camera-sensor`'s timing rule and
//! `testing/board-runs/D10.md`). The driver does not stagger.
//!
//! Landing frame. The driver can name `F` only through the board's link to its receiver. Every
//! post reads the receiver's frame-start count (`camera.receiver` `frame_starts`) before the
//! group's writes and again after them, and `F` is the later count less one, as the landing rule in
//! `contracts/camera-sensor` states. `post_values_at` answers each posted control's frame, and
//! `applied_landing` reads back the last post and that answer. With no link, or a receiver that
//! answers `NOT_SUPPORTED`, `post_values_at` refuses before writing and `applied_landing` answers
//! `NOT_SUPPORTED`; while no frame start has been counted, the same calls answer `BUSY`.
//!
//! Values from a ring. A board that gives the sensor a `values` stream (`[devices.streams.values]`
//! in its board entry, with `job_bytes` of at least 64) takes values as jobs: the consumer pushes an
//! encoded `FrameValues` on that stream's job queue, and the driver reads the queue every
//! `VALUES_POLL_NS` while streaming, or, when the consumer rings the job bell on each post, when the
//! post wakes it (with a `VALUES_BACKSTOP_NS` backstop for a lost wake; untested on board, the check
//! is `testing/board-runs/IDLE-POLLS.md`). Each poll applies the last decodable job it read, under group
//! hold and launched at the next vertical blanking, exactly as `post_values` does, so the same
//! timing applies from the group's write. A value is not written until the poll that reads it: the
//! write completes inside a frame at most one poll later than the post, and that frame is `F`. A
//! consumer that needs a value on a given frame `N` posts it by the frame `N - 2`, at least one poll
//! and one group write (six register transactions) earlier. Jobs that are read while the sensor is
//! stopped or recovering are dropped and never kept (limits clamp, they do not drop), and a `start` drops
//! whatever was posted before it. The driver keeps no value across a restart.
//!
//! Frame-addressed posts. `post_values_for` holds values for a frame (up to `MAX_HELD_POSTS`) and
//! the driver writes each in frame `frame - 2` itself, as `contracts/camera-sensor` states: while it
//! holds one, each tick reads the receiver's frame-start count, writes what is due, and comes back a
//! quarter of a frame period later (the period at the frame length in force, never under
//! [`HELD_POLL_MIN_NS`]). The write is a post as `post_values` makes it, so its landing is read and
//! kept for `applied_landing`. A stop, a start, a mode change, a lost receiver and a recovery drop
//! what is held. Holding and writing allocate nothing.
//!
//! Gain. Analogue gain codes are sixteenths: `0x10` is a gain of one and the law is linear
//! (`GainLaw::Linear`). The sensor has no digital gain the contract can reach.
//!
//! Embedded data. None: `SensorInfo::embedded_data` is `None`, and the driver has no read-back of
//! the values in force for a frame. A caller checks its posts from the timing rule above.
//!
//! The first frame after a start is dropped at the sensor (one frame masked through the frame
//! control block), so `Mode::drop_frames` is 0.
//!
//! The register that programs the OTP memory is never written: `chip::write` is the only write
//! path and refuses it.
//!
//! Failures. A bus error on a control call while streaming is reported to its caller and starts
//! recovery: the next ticks reprogram the sensor and restart it, with the delay between attempts
//! doubling from 250 ms and capped at 8 s, and clearing when an attempt succeeds. While recovering,
//! calls that write to the sensor return `BUSY` and health is failed, with the reason. The driver
//! never gives up and never switches the sensor off on its own. A failed `start` or `stop` is
//! reported and retried by its caller.
//!
//! A sensor that stops sending. A brown-out or a glitch can put the chip in standby with no write
//! failing, so recovery also starts when the linked receiver's frame-start count stops. Once a
//! watch (`RECEIVER_WATCH_NS`, 100 ms) the driver reads the count it already reads for the landing
//! frame; a KNOWN count that has not moved for longer than [`silence_bound_ns`] is a bus error for
//! this purpose: health `Failed("no frame start for over N ms at the frame length in force:
//! restarting the sensor")`, then the backoff and a full `program()`, which writes what the instance
//! holds (mode, frame length, exposure, gain, flips, test pattern), so the recovery is `Kept`. The
//! bound is `max(SILENCE_FRAMES * frame period, SILENCE_MIN_NS)` with the frame period
//! `mode.period_ps(frame_length)` (the contract's one period, lines times line time plus the
//! frame offset) of the longest frame length in force: four periods, never under 250 ms
//! (two watches and a margin). A restart's first frame is given [`FIRST_FRAME_NS`] more, and a
//! restart that still brings no frame fails again at the next backoff step: never a rebind, never
//! giving up. Nothing is judged for a count that is unknown or unsupported (no receiver, a receiver
//! that cannot count, a read that failed), a receiver that is itself failing, a mode whose frames
//! come on demand (`ModeEntry::free_running`; every mode here runs free), a stream that has shown no
//! frame since `start` (a receiver with nothing to write into counts none), or a count that went
//! down (the receiver started again). The count the sensor starts from is read as it is programmed, before
//! its first frame can come, so frames that land before the first watch still count as frames since `start`.
//! The watch reads no register and allocates nothing. A receiver with no
//! buffer to receive into answers `None` ("cannot say now"), so a consumer that holds every buffer
//! is not taken for a silent sensor (`camera.receiver` `frame_starts`).
//!
//! Posts by caller. Each post of control values (`set_controls`, `post_values`, `post_values_at`,
//! `post_values_for`, and the setters, which post one control) is counted against its caller, for up
//! to four callers at once, over a window of [`POST_WINDOW_NS`] (1 s), ended at the first streaming
//! tick after it (the watch runs every 100 ms). A caller that posted more than
//! [`POSTS_PER_FRAME_BOUND`] (2) times a frame period over the window, at the frame length in force,
//! is noted in health until a window within the bound: `Degraded("a caller posts control values
//! more than twice a frame: ...")` with the figures `caller`, `posts_per_s` and `frames_per_s`. Every
//! post is still served, in turn with other callers on the lane: the note says, it never refuses. It
//! ranks above an unconfirmed link and below any failure. Counting is a compare and an add per post,
//! with nothing allocated. A sensor with neither a receiver nor a values ring is not ticked while it
//! streams, so it never ends a window and is never noted.
//!
//! The driver does not carry calibration, 3A or any tuning: those belong to the caller.

#![no_std]

pub mod chip;
#[cfg(feature = "async")]
pub use lemnos_contract_camera_sensor::{
    AsyncBudgetCappedExposure, AsyncCameraControl, AsyncFrameRateVtsControl,
};
pub use lemnos_contract_camera_sensor::{
    BudgetCappedExposure, CameraControl, FrameRateVtsControl, MipiTimingError, MipiTimingMetrics,
    MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod ring_tests;

/// What a test sets to make the selected mode one that sends frames only on demand, which no
/// mode of the table is.
#[cfg(test)]
mod test_hooks {
    extern crate std;
    std::thread_local! {
        pub(crate) static ON_DEMAND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}

/// Whether the selected mode sends frames by itself.
fn sends_by_itself(entry: &ModeEntry) -> bool {
    #[cfg(test)]
    if test_hooks::ON_DEMAND.with(|flag| flag.get()) {
        return false;
    }
    entry.free_running
}

use chip::{
    ANA_CORE_2, ANALOGUE_GAIN, BAYER, CHIP_ID, CHIP_IDS, COMMON, DEFAULT_ADDRESS,
    DEFAULT_EXPOSURE_LINES, DIGITAL_BINNING, EXPOSURE, EXPOSURE_FRACTION_BITS, EXPOSURE_MIN,
    FIRST_FRAMES_MASKED, FLIP_BIT, FORMAT1, FORMAT2, FRAME_LENGTH, FRAME_OFF_COUNT, GATED_CLOCK,
    GROUP_ACCESS, GROUP_HOLD_END, GROUP_HOLD_START, GROUP_LAUNCH, LINE_LENGTH, MIPI_CTRL00,
    MODE_SELECT, MODES, ModeEntry, PLL2_MULTIPLIER, SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING,
    TEST_PATTERN, TEST_PATTERNS,
};
use lemnos_contract_camera_receiver::{CameraReceiver, FrameStarts, MAX_FEED_NAME};
use lemnos_contract_camera_sensor::{
    AppliedLanding, BayerOrder, CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH,
    CameraSensor, Controls, FrameValues, HeldPost, HeldPosts, InForce, Landing, LinkCheck, Mode,
    SensorInfo, check_link, landing_of, launch_frame, write_frame,
};
use lemnos_core::{
    CallerId, Config, ConfigError, ConfigValue, Decode, Description, Dev, ErrorKind, Figures,
    Health, I2c, Item, Key, Kind, Lifecycle, MethodId, Reader, RefusalKind, Result, ResumeRecord,
    Status, StreamHandle, Unit, driver, status_of,
};

/// The name the kernel gives this sensor, when some kernel driver binds it. None here: this driver
/// runs the sensor itself, so no kernel names it, and a link is never confirmed from this side.
const IDENTITY: Option<&[u8]> = None;

/// The reason health gives while the receiver's frame-start count stands still. How long it stood
/// still, and the frame length it stood at, are the figures that go with it.
const SILENT_REASON: &str = "no frame start: restarting the sensor";
/// The health note while a caller posts control values faster than the bound.
const POST_RATE_REASON: &str = "a caller posts control values more than twice a frame: each post is \
     served in turn with other callers, and none is refused";
/// Posts a frame period one caller may make on average over a window before the note.
pub const POSTS_PER_FRAME_BOUND: u64 = 2;
/// The window posts are counted over.
pub const POST_WINDOW_NS: u64 = 1_000_000_000;
/// Callers counted at once; a caller beyond them is not counted until a window ends.
const POST_CALLERS: usize = 4;

/// Posts of control values counted by caller over a window, and the note the last full window
/// left: the caller that posted most over the bound, its posts a second and the frames a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PostRate {
    since: Option<u64>,
    counts: [(Option<CallerId>, u32); POST_CALLERS],
    noted: Option<(CallerId, u64, u64)>,
    /// The most posts a second any caller made in the last full window.
    top_per_s: u64,
}

impl PostRate {
    /// One post by `caller`. A few compares; allocates nothing.
    fn count(&mut self, caller: Option<CallerId>) {
        let Some(caller) = caller else {
            return;
        };
        for slot in &mut self.counts {
            match slot.0 {
                Some(who) if who == caller => {
                    slot.1 = slot.1.saturating_add(1);
                    return;
                }
                None => {
                    *slot = (Some(caller), 1);
                    return;
                }
                Some(_) => {}
            }
        }
    }

    /// Ends the window at `now_ns` once it is [`POST_WINDOW_NS`] long, with frames `period_ps`
    /// apart: the note stands for the window after one whose busiest caller posted more than
    /// [`POSTS_PER_FRAME_BOUND`] a frame, and clears after one that did not.
    fn roll(&mut self, now_ns: u64, period_ps: u128) {
        let since = *self.since.get_or_insert(now_ns);
        let elapsed = now_ns.saturating_sub(since);
        if elapsed < POST_WINDOW_NS {
            return;
        }
        let frames_per_s = 1_000_000_000_000_u128
            .checked_div(period_ps)
            .map_or(0, |per_s| u64::try_from(per_s).unwrap_or(u64::MAX));
        let mut top: Option<(CallerId, u64)> = None;
        for (who, count) in self.counts {
            if let Some(who) = who {
                let per_s = u64::from(count).saturating_mul(1_000_000_000) / elapsed.max(1);
                if top.is_none_or(|(_, most)| per_s > most) {
                    top = Some((who, per_s));
                }
            }
        }
        self.top_per_s = top.map_or(0, |(_, per_s)| per_s);
        self.noted = top
            .filter(|(_, per_s)| {
                frames_per_s > 0 && *per_s > POSTS_PER_FRAME_BOUND.saturating_mul(frames_per_s)
            })
            .map(|(who, per_s)| (who, per_s, frames_per_s));
        self.counts = [(None, 0); POST_CALLERS];
        self.since = Some(now_ns);
    }
}

const START: MethodId = MethodId {
    contract: 0,
    method: 5,
};
const STOP: MethodId = MethodId {
    contract: 0,
    method: 6,
};
/// The controls in force, and the three setters the items for exposure, analogue gain and frame
/// length call (`camera.sensor` methods 15 to 18).
const IN_FORCE: MethodId = MethodId {
    contract: 0,
    method: 15,
};
const SET_EXPOSURE: MethodId = MethodId {
    contract: 0,
    method: 16,
};
const SET_ANALOGUE_GAIN: MethodId = MethodId {
    contract: 0,
    method: 17,
};
const SET_FRAME_LENGTH: MethodId = MethodId {
    contract: 0,
    method: 18,
};

/// The time between a sensor's `start` and its first chip-ID read. The datasheet's power-up
/// timing: at least 1 ms from the supplies to the reset line (t2), at least 5 ms from the reset
/// line to system ready (t3), and 8192 XVCLK cycles before the first SCCB transaction. 10 ms covers
/// those with the board's own rise times.
pub const POWER_UP_NS: u64 = 10_000_000;
/// Settle time after a software reset (`0x0103 = 0x01`) before the next register access.
pub const SOFT_RESET_NS: u64 = 5_000_000;
/// First delay between recovery attempts.
const BACKOFF_FIRST_NS: u64 = 250_000_000;
/// Longest delay between recovery attempts.
const BACKOFF_MAX_NS: u64 = 8_000_000_000;

/// How often a streaming sensor reads its values ring. A posted value waits at most this long.
pub const VALUES_POLL_NS: u64 = 1_000_000;
/// How long a streaming sensor whose values consumer rings the job bell goes without looking at
/// the ring: the backstop for a lost wake. Such a ring is not polled; a post wakes the driver.
pub const VALUES_BACKSTOP_NS: u64 = 1_000_000_000;
/// How often a streaming sensor with a linked receiver asks that receiver whether it is still there.
/// A receiver that has gone (unbound, or its handle stale) takes the stream with it: see
/// [`Ov9782::lost_receiver`].
pub const RECEIVER_WATCH_NS: u64 = 100_000_000;

/// The shortest time between two looks for a held post's frame (a quarter of a frame period
/// otherwise), so a mode with very short frames is not read in a busy loop.
pub const HELD_POLL_MIN_NS: u64 = 250_000;
/// How many frame periods, at the frame length in force, the frame-start count may stand still
/// before the sensor is judged silent. See [`silence_bound_ns`].
pub const SILENCE_FRAMES: u64 = 4;
/// The least time the count may stand still: two watch intervals and this margin. The count is
/// read once a watch, so a frame start is seen up to one interval late and a freeze up to one
/// interval late; this margin is what a late tick may add on top.
pub const SILENCE_MARGIN_NS: u64 = 50_000_000;
/// The floor of the silence bound: two watch intervals and the margin.
pub const SILENCE_MIN_NS: u64 = 2 * RECEIVER_WATCH_NS + SILENCE_MARGIN_NS;
/// What a restarted sensor is given, on top of the bound, to send its first frame: measured on a
/// board, the first frame came about 2 s after a start. Applies after a recovery's `program()`
/// (and after the receiver's count restarted), where frames had been seen before.
pub const FIRST_FRAME_NS: u64 = 3_000_000_000;
/// Frames that must be seen after a frame-length change before the longer of the old and new
/// lengths stops being used for the bound: a change is launched at the next vertical blanking and
/// shows two frames later, so up to three frames can still run at the old length.
const SETTLE_FRAMES: u8 = 3;
/// Most jobs one poll reads. The ring holds at most 64 (`lemnos-wire` `MAX_JOB_SLOTS`).
const MAX_JOBS_PER_POLL: usize = 64;
/// Bytes read of one job: an encoded `FrameValues` fits, and this runs on small stacks. A longer
/// job isn't one; the ring refuses to hand it over and stays stuck on it until the stream restarts.
pub const JOB_BYTES: usize = 64;

/// The delay before recovery attempt `attempt` (from 0), doubling to the cap.
const fn backoff_ns(attempt: u32) -> u64 {
    let shifted = BACKOFF_FIRST_NS << if attempt > 5 { 5 } else { attempt };
    if shifted > BACKOFF_MAX_NS {
        BACKOFF_MAX_NS
    } else {
        shifted
    }
}

/// Why the driver is recovering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A register write failed while streaming.
    Bus,
    /// The linked receiver's frame-start count stood still for this many milliseconds. The figure
    /// goes with the reason (see [`Lifecycle::figures`]), so the reason itself is a fixed text.
    Silent(u64),
}

/// What the watch on the receiver's frame-start count knows. Judges nothing by itself: see
/// [`Ov9782::judge`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Watch {
    /// The next time the count is judged.
    due: u64,
    /// The count at the last watch, `None` when there is no baseline.
    last: Option<u64>,
    /// The count the sensor was started from, read as it is programmed and before it can stream.
    /// The first watch that sees a count measures it from here, so frames that come before the
    /// first watch are frames since the start, not a baseline. `None` when the read failed.
    before: Option<u64>,
    /// When the count last differed from the one before (the watch that saw it), or the baseline.
    since: u64,
    /// The count has moved since the sensor was last programmed: the sensor and the receiver are
    /// both seen working.
    advanced: bool,
    /// The count has moved at some time since the stream started.
    ever: bool,
    /// Silent restarts in a row without a frame after them: the next backoff step.
    streak: u32,
    /// The longest frame length held since a change, until it has settled; 0 when none.
    held_frame: u32,
    settled: u8,
}

impl Watch {
    /// One watch of a known count. Returns how long it has stood still, 0 when it moved or
    /// this is the baseline. The first known count after the sensor was programmed is measured
    /// from [`Watch::before`] when that was read, so a count that moved before this watch counts.
    fn observe(&mut self, now_ns: u64, count: u64) -> u64 {
        if self.last.is_none()
            && let Some(before) = self.before.take()
        {
            self.last = Some(before);
            self.since = now_ns;
        }
        match self.last {
            Some(last) if count == last => now_ns.saturating_sub(self.since),
            Some(last) if count > last => {
                self.last = Some(count);
                self.since = now_ns;
                self.advanced = true;
                self.ever = true;
                self.streak = 0;
                self.settled = self.settled.saturating_add(1);
                if self.settled >= SETTLE_FRAMES {
                    self.held_frame = 0;
                }
                0
            }
            // A first read, or a count lower than before: the receiver started again.
            _ => {
                self.last = Some(count);
                self.since = now_ns;
                self.advanced = false;
                0
            }
        }
    }

    /// No judgement now: the count is not known, or not the sensor's to answer for.
    fn forget(&mut self) {
        self.last = None;
        self.advanced = false;
    }

    /// The sensor was just programmed and told to stream: frames are due again.
    fn programmed(&mut self) {
        self.forget();
        self.held_frame = 0;
        self.settled = 0;
        self.due = 0;
    }
}

/// How long the receiver's frame-start count may stand still before the sensor is judged silent,
/// at `frame_length` lines of `line_time_ps`:
///
/// `max(SILENCE_FRAMES * frame period, SILENCE_MIN_NS)`, the frame period being the one period of the
/// contract, `mode.period_ps(frame_length)` (`frame_length * line_time + frame_offset_ps`), given
/// here in picoseconds. It scales with the frame length in force: a long frame is a long
/// silence that is not one.
const fn silence_bound_ns(period_ps: u128) -> u64 {
    let frames = if period_ps <= (u64::MAX / SILENCE_FRAMES) as u128 {
        ((period_ps as u64) * SILENCE_FRAMES) / 1000
    } else {
        let wide = SILENCE_FRAMES as u128 * period_ps / 1000;
        if wide > u64::MAX as u128 {
            u64::MAX
        } else {
            wide as u64
        }
    };
    if frames > SILENCE_MIN_NS {
        frames
    } else {
        SILENCE_MIN_NS
    }
}

/// Where the driver is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not streaming.
    Stopped,
    /// Started on a chip never read: the first chip-ID read and software reset are due at `due`,
    /// which a tick sets [`POWER_UP_NS`] after the start. Nothing has been written to the bus.
    PowerUp {
        due: Option<u64>,
    },
    /// Software reset (`0x0103 = 0x01`) has been written: mode programming is due at `due`, which
    /// is [`SOFT_RESET_NS`] later. `recovery` is `Some(attempt)` when this reset is part of
    /// recovery, and `None` on a normal start, mode switch or resume.
    Resetting {
        due: Option<u64>,
        recovery: Option<u32>,
    },
    Streaming,
    /// A write failed while streaming: ticks are resetting, reprogramming and restarting the sensor.
    Recovering {
        attempt: u32,
        /// When the next attempt is due. `None` until a tick has had the host's clock.
        due: Option<u64>,
    },
}

/// The control values in force: what `start` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Current {
    exposure: u32,
    analogue_gain: u32,
    frame_length: u32,
    /// The `CLAMP_*` bits of the last request that changed a value to a limit.
    clamped: u8,
}

impl Current {
    /// The values of no mode: nothing is selected, so nothing reads them.
    const fn zero() -> Self {
        Self {
            exposure: 0,
            analogue_gain: 0,
            frame_length: 0,
            clamped: 0,
        }
    }

    fn defaults(mode: &ModeEntry) -> Self {
        Self {
            exposure: DEFAULT_EXPOSURE_LINES << EXPOSURE_FRACTION_BITS,
            analogue_gain: chip::ANALOGUE_GAIN_RANGE.unity,
            frame_length: mode.frame_length_default(),
            clamped: 0,
        }
    }

    /// `controls` over these values, each clamped to `mode`'s limits, and the clamp bits. Nothing is
    /// written. The frame length is clamped first, because the exposure's limit depends on it: an
    /// exposure the new frame cannot hold is pulled in to the longest it allows, even when the request
    /// did not name the exposure.
    fn merged(self, controls: &Controls, mode: &ModeEntry) -> Result<Self> {
        // The sensor has no digital gain the contract can reach, so the control is not there at all.
        if controls.digital_gain.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut clamped = 0;
        let frame_length = clamp_to(
            controls.frame_length.unwrap_or(self.frame_length),
            mode.frame_length_min(),
            mode.frame_length_max(),
            CLAMP_FRAME_LENGTH,
            &mut clamped,
        );
        let gain = chip::ANALOGUE_GAIN_RANGE;
        let analogue_gain = clamp_to(
            controls.analogue_gain.unwrap_or(self.analogue_gain),
            gain.min,
            gain.max,
            CLAMP_ANALOGUE_GAIN,
            &mut clamped,
        );
        let exposure = clamp_to(
            controls.exposure.unwrap_or(self.exposure),
            EXPOSURE_MIN,
            chip::exposure_max(frame_length),
            CLAMP_EXPOSURE,
            &mut clamped,
        );
        Ok(Self {
            exposure,
            analogue_gain,
            frame_length,
            clamped,
        })
    }
}

/// `value` within `min..=max`, and the bit `flag` set in `clamped` when it had to move.
fn clamp_to(value: u32, min: u32, max: u32, flag: u8, clamped: &mut u8) -> u32 {
    let applied = value.clamp(min, max);
    if applied != value {
        *clamped |= flag;
    }
    applied
}

/// The registers one request writes: each control it named at its applied value, and the exposure too
/// when a frame change has pulled the held exposure in, so the sensor never holds one longer than its
/// frame allows.
fn registers_for(controls: &Controls, current: &Current, merged: &Current) -> Controls {
    Controls {
        exposure: (controls.exposure.is_some() || merged.exposure != current.exposure)
            .then_some(merged.exposure),
        analogue_gain: (controls.analogue_gain.is_some()
            || merged.analogue_gain != current.analogue_gain)
            .then_some(merged.analogue_gain),
        digital_gain: None,
        frame_length: controls.frame_length.map(|_| merged.frame_length),
    }
}

/// The bind-time check of the board's link: asks the linked receiver what is wired to its input,
/// and compares it with this sensor. No link is nothing to confirm; a receiver that can't be asked
/// fails the bind, which is retried.
fn link_check(receiver: Option<&mut Dev<dyn CameraReceiver>>) -> Result<LinkCheck> {
    let Some(receiver) = receiver else {
        return Ok(LinkCheck::Unknown(
            "the board names no receiver for this sensor",
        ));
    };
    let mut name = [0; MAX_FEED_NAME];
    let answer = receiver.source(&mut name).map(|len| &name[..len]);
    check_link(answer, IDENTITY)
}

/// What a read of the linked receiver's frame-start count gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Count(FrameStarts),
    /// No frame start counted yet, or the receiver cannot say right now.
    Unknown,
    /// The receiver cannot count frame starts, or no receiver is linked.
    Unsupported,
}

/// Where a post's landing stands once it is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Known(Landing),
    Unknown,
    Unsupported,
}

/// An OV9782 sensor.
#[driver("ov9782", provides = [CameraSensor])]
pub struct Ov9782 {
    #[needs]
    bus: I2c,
    /// Jobs carrying `FrameValues`, from the consumer. Absent when the board gives no stream.
    #[needs(optional, job)]
    values: Option<StreamHandle>,
    /// The receiver the board links this sensor to. Asked once, at bind, whether it is wired to
    /// this sensor ([`LinkCheck`]); kept so the link stays in the board's hands.
    #[link]
    _receiver: Option<Dev<dyn CameraReceiver>>,
    /// The last look at the values ring stopped at [`MAX_JOBS_PER_POLL`] with jobs perhaps left.
    values_left: bool,
    /// What the bind found about the link; reported by `health`.
    link_check: LinkCheck,
    address: u8,
    continuous_clock: bool,
    /// The selected mode and its control values in force.
    selected: Option<(u16, Current)>,
    state: State,
    /// Why, while the state is `Recovering`.
    cause: Cause,
    watch: Watch,
    flip_horizontal: bool,
    flip_vertical: bool,
    test_pattern: u16,
    applied: Option<FrameValues>,
    /// The last post accepted, with where it landed.
    last: Option<(FrameValues, Outcome)>,
    /// Posts held for a frame (`post_values_for`), each written by a tick in its write frame.
    held: HeldPosts,
    /// Set once the chip-ID read has answered. Until then a start goes through `PowerUp`.
    powered: bool,
    /// The caller of the call in progress, told by the host (`Lifecycle::caller`).
    caller: Option<CallerId>,
    /// Posts of control values by caller (see [`PostRate`]).
    posts: PostRate,
    /// The caller whose START started the sensor. Its going away (`Lifecycle::caller_gone`)
    /// stops the sensor: nothing else owns a stream the client left running.
    owner: Option<CallerId>,
}

/// The version of the resume record's layout: a record of another version is not restored.
const RESUME_VERSION: u8 = 1;
/// The bytes of a resume record (see [`Lifecycle::resume_record`]).
const RESUME_LEN: usize = 27;
const FLAG_SELECTED: u8 = 1 << 0;
const FLAG_STREAMING: u8 = 1 << 1;
const FLAG_FLIP_H: u8 = 1 << 2;
const FLAG_FLIP_V: u8 = 1 << 3;
const FLAG_OWNED: u8 = 1 << 4;

/// What a resume record says, decoded. Written by `resume_record`, read back by `resume`.
struct Saved {
    selected: bool,
    index: u16,
    current: Current,
    streaming: bool,
    flip_horizontal: bool,
    flip_vertical: bool,
    test_pattern: u16,
    owner: Option<CallerId>,
}

impl Saved {
    /// The record's values, or `None` for bytes that are not a record of this layout, or a mode
    /// this driver does not have.
    fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; RESUME_LEN] = bytes.try_into().ok()?;
        if bytes[0] != RESUME_VERSION {
            return None;
        }
        let flags = bytes[1];
        let le16 = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
        let le32 = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let index = le16(2);
        if flags & FLAG_SELECTED != 0 && usize::from(index) >= MODES.len() {
            return None;
        }
        let mut owner = [0; 8];
        owner.copy_from_slice(&bytes[19..27]);
        Some(Self {
            selected: flags & FLAG_SELECTED != 0,
            index,
            current: Current {
                exposure: le32(4),
                analogue_gain: le32(8),
                frame_length: le32(12),
                clamped: bytes[16],
            },
            streaming: flags & FLAG_STREAMING != 0,
            flip_horizontal: flags & FLAG_FLIP_H != 0,
            flip_vertical: flags & FLAG_FLIP_V != 0,
            test_pattern: le16(17),
            owner: (flags & FLAG_OWNED != 0).then(|| CallerId(u64::from_le_bytes(owner))),
        })
    }
}

/// The settings a board file gives the sensor.
const KEYS: &[Key] = &[
    Key::optional("address", Kind::Int),
    Key::optional("continuous_clock", Kind::Bool),
];

impl Lifecycle for Ov9782 {
    type Needs = Ov9782Needs;
    // Everything this driver does to hardware goes through its needs.
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;
    const TICKS: bool = true;
    // The host says who is calling, so a caller that goes away can stop the sensor it started.
    const TRACKS_CALLERS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if let Some(address) = cfg.int("address")
            && !(0x08..=0x77).contains(&address)
        {
            return Err(ConfigError::new(
                "address",
                "must be a 7-bit address, 0x08 to 0x77",
            ));
        }
        Ok(())
    }

    fn caller(&mut self, caller: CallerId) {
        self.caller = Some(caller);
    }

    fn caller_gone(&mut self, caller: CallerId) {
        if self.owner == Some(caller) {
            self.owner = None;
            // A bus error on the standby write is reported by `stop`'s own path; the sensor then
            // stays as the bus left it (see the PR's notes on a failed standby).
            let _ = CameraSensor::stop(self);
        }
    }

    /// What a rebind keeps: the mode and the controls in force, the flips and the test pattern,
    /// whether the sensor was started and whose START it was. Read from the driver's own fields.
    fn resume_record(&self) -> Option<ResumeRecord> {
        let mut out = [0; RESUME_LEN];
        out[0] = RESUME_VERSION;
        let (index, current) = self.selected.unwrap_or((0, Current::zero()));
        let flags = [
            (self.selected.is_some(), FLAG_SELECTED),
            (self.state != State::Stopped, FLAG_STREAMING),
            (self.flip_horizontal, FLAG_FLIP_H),
            (self.flip_vertical, FLAG_FLIP_V),
            (self.owner.is_some(), FLAG_OWNED),
        ];
        out[1] = flags
            .iter()
            .fold(0, |bits, (on, bit)| if *on { bits | bit } else { bits });
        out[2..4].copy_from_slice(&index.to_le_bytes());
        out[4..8].copy_from_slice(&current.exposure.to_le_bytes());
        out[8..12].copy_from_slice(&current.analogue_gain.to_le_bytes());
        out[12..16].copy_from_slice(&current.frame_length.to_le_bytes());
        out[16] = current.clamped;
        out[17..19].copy_from_slice(&self.test_pattern.to_le_bytes());
        let owner = self.owner.map_or(0, |owner| owner.0);
        out[19..27].copy_from_slice(&owner.to_le_bytes());
        ResumeRecord::new(&out)
    }

    /// Restores what [`Lifecycle::resume_record`] kept, on a sensor that is freshly bound: the
    /// selection and controls, and, when it was started, issues a software reset so the next ticks
    /// wait [`SOFT_RESET_NS`] and program the whole configuration from them, as the restart after a
    /// bus error does. A record that does not decode, or a sensor that cannot be reset now (the bus
    /// refuses it), is a fresh start: `false`, with nothing selected and nothing running.
    fn resume(&mut self, record: &ResumeRecord) -> bool {
        let Some(saved) = Saved::decode(record.bytes()) else {
            return false;
        };
        if self.state != State::Stopped || self.selected.is_some() {
            return false;
        }
        self.flip_horizontal = saved.flip_horizontal;
        self.flip_vertical = saved.flip_vertical;
        self.test_pattern = saved.test_pattern;
        self.selected = saved.selected.then_some((saved.index, saved.current));
        if !saved.streaming {
            return true;
        }
        if self.selected.is_none() {
            return false;
        }
        self.watch = Watch::default();
        self.posts = PostRate::default();
        self.owner = saved.owner;
        match self.issue_reset() {
            Ok(()) => {
                self.state = State::Resetting {
                    due: None,
                    recovery: None,
                };
                true
            }
            Err(_) => {
                self.state = State::Stopped;
                self.selected = None;
                self.owner = None;
                false
            }
        }
    }

    fn start(needs: Ov9782Needs, cfg: &Config<'_>) -> Result<Self> {
        let mut needs = needs;
        let address = address_from_config(cfg)?;
        identify_at_bind(&mut needs.bus, address, cfg)?;
        let link_check = link_check(needs._receiver.as_mut())?;
        Ok(Self {
            bus: needs.bus,
            values: needs.values,
            values_left: false,
            _receiver: needs._receiver,
            link_check,
            address: address_from_config(cfg)?,
            continuous_clock: continuous_clock_from_config(cfg)?,
            selected: None,
            state: State::Stopped,
            cause: Cause::Bus,
            watch: Watch::default(),
            flip_horizontal: false,
            flip_vertical: false,
            test_pattern: 0,
            applied: None,
            last: None,
            held: HeldPosts::new(),
            powered: false,
            caller: None,
            posts: PostRate::default(),
            owner: None,
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(Item::action("start", START));
        out.add(Item::action("stop", STOP));
        // The controls in force, and their setters. Exposure and frame length take their ranges
        // from the selected mode. Before a mode is selected they carry the envelope over every mode:
        // the frame length from the least minimum to the greatest maximum, and the exposure up to
        // the most the greatest frame length allows. A client can read the bounds any mode can take
        // before it chooses one. The setters still refuse until a mode is selected (nothing is
        // written), so the envelope is what a mode may take, not what the setter accepts now.
        // Analogue gain's codes are the same in every mode.
        let gain = chip::ANALOGUE_GAIN_RANGE;
        let (exposure_max, frame) = match self.selected {
            Some((index, current)) => {
                let mode = MODES[usize::from(index)].describe(self.continuous_clock);
                (
                    Some(i64::from(
                        chip::exposure_max(current.frame_length) >> EXPOSURE_FRACTION_BITS,
                    )),
                    Some((
                        i64::from(mode.frame_length_min),
                        i64::from(mode.frame_length_max),
                    )),
                )
            }
            None => {
                let (min, max) = MODES.iter().fold((u32::MAX, 0), |(lo, hi), entry| {
                    let mode = entry.describe(self.continuous_clock);
                    (lo.min(mode.frame_length_min), hi.max(mode.frame_length_max))
                });
                (
                    Some(i64::from(chip::exposure_max(max) >> EXPOSURE_FRACTION_BITS)),
                    Some((i64::from(min), i64::from(max))),
                )
            }
        };
        let lines = i64::from(EXPOSURE_MIN >> EXPOSURE_FRACTION_BITS);
        let mut exposure = Item::value("exposure", IN_FORCE)
            .field("exposure_lines")
            .unit(Unit::Line, 0);
        // A control has a name of its own: the read below is `exposure`, so a client's set finds this one.
        let mut exposure_set = Item::control("set_exposure", SET_EXPOSURE).unit(Unit::Line, 0);
        if let Some(max) = exposure_max {
            exposure = exposure.range(lines, max).step(1);
            exposure_set = exposure_set.range(lines, max).step(1);
        }
        out.add(exposure);
        out.add(exposure_set);
        let mut frame_value = Item::value("frame_length", IN_FORCE)
            .field("frame_length")
            .unit(Unit::Line, 0);
        let mut frame_set = Item::control("set_frame_length", SET_FRAME_LENGTH).unit(Unit::Line, 0);
        if let Some((min, max)) = frame {
            frame_value = frame_value.range(min, max).step(1);
            frame_set = frame_set.range(min, max).step(1);
        }
        out.add(frame_value);
        out.add(frame_set);
        out.add(
            // The value is the register code: 0x10 is one times, so a ratio with no unit.
            Item::value("analogue_gain", IN_FORCE)
                .dimensionless()
                .field("analogue_gain")
                .range(i64::from(gain.min), i64::from(gain.max))
                .step(i64::from(gain.step)),
        );
        out.add(
            Item::control("set_analogue_gain", SET_ANALOGUE_GAIN)
                .dimensionless()
                .range(i64::from(gain.min), i64::from(gain.max))
                .step(i64::from(gain.step)),
        );
    }

    fn figures(&self) -> Figures {
        // The silence's length, and the frame length in force it was measured at (the figures go
        // with the reason, so both are read now, under the same state).
        match (self.state, self.cause) {
            (
                State::Recovering { .. }
                | State::Resetting {
                    recovery: Some(_), ..
                },
                Cause::Silent(ms),
            ) => {
                let frame_length = self.selected.map_or(0, |(_, c)| c.frame_length);
                Figures::NONE
                    .with("silent_ms", ms as i64)
                    .with("frame_length", i64::from(frame_length))
            }
            (State::Streaming, _) if self.health() == Health::Degraded(POST_RATE_REASON) => {
                match self.posts.noted {
                    Some((caller, per_s, frames_per_s)) => Figures::NONE
                        .with("caller", i64::try_from(caller.0).unwrap_or(i64::MAX))
                        .with("posts_per_s", i64::try_from(per_s).unwrap_or(i64::MAX))
                        .with(
                            "frames_per_s",
                            i64::try_from(frames_per_s).unwrap_or(i64::MAX),
                        ),
                    None => Figures::NONE,
                }
            }
            _ => Figures::NONE,
        }
    }

    /// The state (0 stopped, 1 powering up, 2 resetting, 3 streaming, 4 recovering), the
    /// receiver's frame-start count at the last watch (-1 when unknown), how long it has stood
    /// still at that watch, and the most posts a second a caller made in the last full window.
    fn diagnostics(&self) -> Figures {
        let state = match self.state {
            State::Stopped => 0,
            State::PowerUp { .. } => 1,
            State::Resetting { .. } => 2,
            State::Streaming => 3,
            State::Recovering { .. } => 4,
        };
        let watched = self.watch.due.saturating_sub(RECEIVER_WATCH_NS);
        Figures::NONE
            .with("state", state)
            .with(
                "frame_starts",
                self.watch
                    .last
                    .map_or(-1, |count| i64::try_from(count).unwrap_or(i64::MAX)),
            )
            .with(
                "still_ms",
                i64::try_from(watched.saturating_sub(self.watch.since) / 1_000_000)
                    .unwrap_or(i64::MAX),
            )
            .with(
                "posts_per_s",
                i64::try_from(self.posts.top_per_s).unwrap_or(i64::MAX),
            )
    }

    fn health(&self) -> Health {
        // A mismatch is the first thing to report. Recovery, when it's under way, is next; an
        // unconfirmed link is what remains.
        if let LinkCheck::Mismatch(reason) = self.link_check {
            return Health::Failed(reason);
        }
        match (self.state, self.link_check) {
            (
                State::Recovering { .. }
                | State::Resetting {
                    recovery: Some(_), ..
                },
                _,
            ) => Health::Failed(match self.cause {
                Cause::Bus => "bus error while streaming: restarting the sensor",
                Cause::Silent(_) => SILENT_REASON,
            }),
            (State::PowerUp { .. }, _) => Health::Degraded("powering up"),
            (State::Resetting { recovery: None, .. }, _) => Health::Degraded("resetting"),
            // What a caller is doing now outranks what the board left unconfirmed.
            (State::Streaming, _) if self.posts.noted.is_some() => {
                Health::Degraded(POST_RATE_REASON)
            }
            (_, LinkCheck::Unknown(reason)) => Health::Degraded(reason),
            _ => Health::Ok,
        }
    }

    /// Streaming with a values stream: reads the ring and applies its latest job, then waits one
    /// poll. PowerUp and Resetting: wait their non-blocking settle periods before resetting or
    /// programming the sensor. Recovering: drops what the ring holds and runs a due recovery
    /// attempt, polling too when there is a ring. Stopped: nothing is due.
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        match self.state {
            State::Stopped => None,
            State::PowerUp { due } => match due {
                None => {
                    let at = now_ns.saturating_add(POWER_UP_NS);
                    self.state = State::PowerUp { due: Some(at) };
                    Some(at)
                }
                Some(at) if now_ns < at => Some(at),
                Some(_) => match self.issue_reset() {
                    Ok(()) => {
                        let at = now_ns.saturating_add(SOFT_RESET_NS);
                        self.state = State::Resetting {
                            due: Some(at),
                            recovery: None,
                        };
                        Some(at)
                    }
                    // The first attempt failed: recovery takes over, from the bottom of its
                    // backoff.
                    Err(_) => {
                        self.cause = Cause::Bus;
                        self.state = State::Recovering {
                            attempt: 0,
                            due: None,
                        };
                        let next = self.recover(now_ns, 0, None);
                        self.with_values_poll(now_ns, next)
                    }
                },
            },
            State::Resetting { due, recovery } => {
                if recovery.is_some() {
                    self.discard_values();
                    self.held.clear();
                }
                match due {
                    None => {
                        let at = now_ns.saturating_add(SOFT_RESET_NS);
                        self.state = State::Resetting {
                            due: Some(at),
                            recovery,
                        };
                        if recovery.is_some() {
                            self.with_values_poll(now_ns, Some(at))
                        } else {
                            Some(at)
                        }
                    }
                    Some(at) if now_ns < at => {
                        if recovery.is_some() {
                            self.with_values_poll(now_ns, Some(at))
                        } else {
                            Some(at)
                        }
                    }
                    Some(_) => {
                        self.discard_values();
                        match self.program() {
                            Ok(()) => {
                                self.state = State::Streaming;
                                self.watch.programmed();
                                self.streaming_tick(now_ns)
                            }
                            Err(_) => {
                                let attempt = recovery.map_or(0, |a| a.saturating_add(1));
                                if recovery.is_none() {
                                    self.cause = Cause::Bus;
                                }
                                let at = now_ns.saturating_add(backoff_ns(attempt));
                                self.state = State::Recovering {
                                    attempt,
                                    due: Some(at),
                                };
                                self.with_values_poll(now_ns, Some(at))
                            }
                        }
                    }
                }
            }
            State::Streaming => {
                if let Some(period_ps) = self.period_in_force_ps() {
                    self.posts.roll(now_ns, period_ps);
                }
                let read = self.read_starts();
                if matches!(read, Some(Err(Status::NO_DEVICE | Status::STALE_HANDLE))) {
                    self.lost_receiver();
                    return None;
                }
                if let Some(read) = read
                    && self.judge(now_ns, read)
                {
                    // Recovering now: its first tick schedules the attempt.
                    return self.tick(now_ns);
                }
                self.take_values();
                self.write_held();
                let poll = self.values_due(now_ns);
                let held = (!self.held.is_empty() && self.state == State::Streaming)
                    .then(|| now_ns.saturating_add(self.held_poll_ns()));
                let poll = match (poll, held) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                if self._receiver.is_some() {
                    let watch = now_ns.saturating_add(RECEIVER_WATCH_NS);
                    Some(poll.map_or(watch, |at| at.min(watch)))
                } else {
                    poll
                }
            }
            State::Recovering { attempt, due } => {
                self.discard_values();
                self.held.clear();
                let next = self.recover(now_ns, attempt, due);
                self.with_values_poll(now_ns, next)
            }
        }
    }
}

impl Ov9782 {
    /// Clamps `next` with `VALUES_POLL_NS` when a values ring is attached.
    fn with_values_poll(&self, now_ns: u64, next: Option<u64>) -> Option<u64> {
        match self.values_due(now_ns) {
            Some(poll) => Some(next.map_or(poll, |at| at.min(poll))),
            None => next,
        }
    }

    /// When the values ring is next looked at, if there is one: at [`VALUES_POLL_NS`], or for a
    /// consumer that rings the job bell at the [`VALUES_BACKSTOP_NS`] backstop, since its post
    /// wakes the driver. At once when the last look left jobs on the ring.
    fn values_due(&self, now_ns: u64) -> Option<u64> {
        let values = self.values.as_ref()?;
        Some(if self.values_left {
            now_ns
        } else if values.jobs_ring() {
            now_ns.saturating_add(VALUES_BACKSTOP_NS)
        } else {
            now_ns.saturating_add(VALUES_POLL_NS)
        })
    }

    /// Next tick once streaming starts (no held posts yet).
    fn streaming_tick(&self, now_ns: u64) -> Option<u64> {
        let poll = self.values_due(now_ns);
        let watch = self
            ._receiver
            .as_ref()
            .map(|_| now_ns.saturating_add(RECEIVER_WATCH_NS));
        match (poll, watch) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Runs a due recovery attempt: issues a software reset and transitions to `State::Resetting`
    /// so the chip settles for [`SOFT_RESET_NS`] before `program()`. Returns when the next tick is
    /// due.
    fn recover(&mut self, now_ns: u64, attempt: u32, due: Option<u64>) -> Option<u64> {
        match due {
            None => {
                let at = now_ns.saturating_add(backoff_ns(attempt));
                self.state = State::Recovering {
                    attempt,
                    due: Some(at),
                };
                Some(at)
            }
            Some(at) if now_ns < at => Some(at),
            Some(_) => match self.issue_reset() {
                Ok(()) => {
                    let at = now_ns.saturating_add(SOFT_RESET_NS);
                    self.state = State::Resetting {
                        due: Some(at),
                        recovery: Some(attempt),
                    };
                    Some(at)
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

    /// Reads every job the poll finds and applies the last one that decodes. A job that does not
    /// decode is skipped. A bus error drops the job: the earlier jobs of the same poll are dropped with
    /// it, as the later one is the one the sensor would latch. A value outside the limits is clamped.
    fn take_values(&mut self) {
        let Some(values) = self.values.as_mut() else {
            return;
        };
        let mut buf = [0u8; JOB_BYTES];
        let mut latest = None;
        let mut read = 0;
        while read < MAX_JOBS_PER_POLL {
            match values.next_job(&mut buf) {
                Ok(Some(len)) => {
                    read += 1;
                    if let Some(decoded) = decode_job(&buf[..len]) {
                        latest = Some(decoded);
                    }
                }
                _ => break,
            }
        }
        self.values_left = read == MAX_JOBS_PER_POLL;
        if let Some(values) = latest {
            let _ = self.apply(values);
        }
    }

    /// Reads and drops every job the ring holds, so none of them is applied later.
    fn discard_values(&mut self) {
        let Some(values) = self.values.as_mut() else {
            return;
        };
        let mut buf = [0u8; JOB_BYTES];
        let mut read = 0;
        while read < MAX_JOBS_PER_POLL && matches!(values.next_job(&mut buf), Ok(Some(_))) {
            read += 1;
        }
        self.values_left = read == MAX_JOBS_PER_POLL;
    }

    /// Writes every held post whose write frame has begun, soonest first, each as its own group.
    /// The frame in progress is read once, from the receiver's count; with no count nothing is
    /// written now and the post stays held. A post the driver reaches only after its write frame
    /// (this thread held off past it) is written at once and lands later, as `applied_landing`
    /// then says.
    fn write_held(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let Probe::Count(starts) = self.probe() else {
            return;
        };
        let Some(current) = starts.count.checked_sub(1) else {
            return;
        };
        while self.state == State::Streaming {
            let Some(post) = self.held.take_due(current) else {
                break;
            };
            let _ = self.post(post.values, false);
        }
    }

    /// A quarter of a frame period at the frame length in force, never under [`HELD_POLL_MIN_NS`].
    fn held_poll_ns(&self) -> u64 {
        let Ok((entry, current)) = self.mode_entry() else {
            return HELD_POLL_MIN_NS;
        };
        let period_ps = entry
            .describe(self.continuous_clock)
            .period_ps(current.frame_length);
        // Fast path avoids 128-bit division (`__udivti3`) for every normal frame period.
        let quarter_ns = if period_ps <= u64::MAX as u128 {
            (period_ps as u64) / 4000
        } else {
            u64::try_from(period_ps / 4000).unwrap_or(u64::MAX)
        };
        quarter_ns.max(HELD_POLL_MIN_NS)
    }

    /// Writes `values` under group hold, checked against the limits first. A bus error while
    /// writing starts recovery; nothing is recorded as applied. Values read from the ring make no
    /// caller to answer to, so their landing is recorded and not returned.
    fn apply(&mut self, values: FrameValues) -> Result<()> {
        self.post(values, false).map(|_| ())
    }

    /// Asks the linked receiver for its frame-start count. A read that fails is not a count, so it
    /// is `Unknown` here; the caller decides whether that refuses a post.
    fn probe(&mut self) -> Probe {
        let Some(receiver) = self._receiver.as_mut() else {
            return Probe::Unsupported;
        };
        match receiver.frame_starts() {
            Ok(Some(count)) => Probe::Count(count),
            Ok(None) => Probe::Unknown,
            Err(Status::NOT_SUPPORTED) => Probe::Unsupported,
            Err(_) => Probe::Unknown,
        }
    }

    /// Posts `values` under group hold, and reads where the group lands.
    ///
    /// The count is read before the group's writes and again after them, the launch being the last
    /// write. The landing frame is `launch_frame` of the two reads (the later frame when a frame
    /// start came during the writes), and each posted control shows `delay` frames after it, with
    /// the mode's delays. With `must_know`, a post whose landing cannot be read is refused before
    /// anything is written: `BUSY` when no frame start is counted yet, `NOT_SUPPORTED` when there
    /// is no link or the receiver cannot count.
    fn post(&mut self, values: FrameValues, must_know: bool) -> Result<Outcome> {
        let (entry, current) = self.mode_entry()?;
        self.check_not_recovering()?;
        let merged = current.merged(&values.controls, entry)?;
        let registers = registers_for(&values.controls, &current, &merged);
        let mode = entry.describe(self.continuous_clock);
        let delays = [
            mode.exposure_delay,
            mode.gain_delay,
            mode.frame_length_delay,
        ];
        let before = self.probe();
        if must_know {
            match before {
                Probe::Count(_) => {}
                Probe::Unknown => return Err(Status::BUSY),
                Probe::Unsupported => return Err(Status::NOT_SUPPORTED),
            }
        }
        match self.write_group(&registers) {
            Ok(()) => {
                self.keep(merged);
                self.applied = Some(values);
            }
            Err(status) => return Err(self.fail(status)),
        }
        let after = self.probe();
        let outcome = match (before, after) {
            (Probe::Count(before), Probe::Count(after)) => Outcome::Known(landing_of(
                launch_frame(before, after),
                delays,
                &values.controls,
            )),
            (Probe::Unsupported, _) | (_, Probe::Unsupported) => Outcome::Unsupported,
            _ => Outcome::Unknown,
        };
        self.last = Some((values, outcome));
        Ok(outcome)
    }

    /// Writes one register.
    fn reg(&mut self, register: u16, value: u8) -> Result<()> {
        chip::write(&mut self.bus, self.address, register, value)
    }

    /// Writes `value` across `count` consecutive registers from `register`, high byte first.
    fn multi(&mut self, register: u16, value: u32, count: u16) -> Result<()> {
        for offset in 0..count {
            let shift = 8 * u32::from(count - 1 - offset);
            self.reg(register + offset, (value >> shift) as u8)?;
        }
        Ok(())
    }

    /// The selected mode, or `INVALID_ARGUMENT` before one is selected.
    fn mode_entry(&self) -> Result<(&'static ModeEntry, Current)> {
        // No mode yet: a precondition the caller must take first, not a bad argument.
        let (index, current) = self.selected.ok_or(Status::FAILED_PRECONDITION)?;
        Ok((&MODES[usize::from(index)], current))
    }

    /// Remembers the control values in force for the selected mode. A frame length that changes
    /// keeps the longer of the two in the silence bound until frames at the new one are seen.
    fn keep(&mut self, current: Current) {
        if let Some((_, slot)) = &mut self.selected {
            if slot.frame_length != current.frame_length {
                self.watch.held_frame = self.watch.held_frame.max(slot.frame_length);
                self.watch.settled = 0;
            }
            *slot = current;
        }
    }

    /// Reads the linked receiver's frame-start count; `None` with no receiver linked.
    fn read_starts(&mut self) -> Option<Result<Option<FrameStarts>>> {
        self._receiver
            .as_mut()
            .map(|receiver| receiver.frame_starts())
    }

    /// Whether the linked receiver has gone: unbound, or its handle no longer names it. A receiver
    /// that answers with any other status is still there.
    fn receiver_lost(&mut self) -> bool {
        matches!(
            self.read_starts(),
            Some(Err(Status::NO_DEVICE | Status::STALE_HANDLE))
        )
    }

    /// The frame period at the frame length in force, in picoseconds.
    fn period_in_force_ps(&self) -> Option<u128> {
        let (entry, current) = self.mode_entry().ok()?;
        Some(
            entry
                .describe(self.continuous_clock)
                .period_ps(current.frame_length),
        )
    }

    /// The silence bound now, from the mode and the longest frame length in force.
    fn silence_bound(&self) -> Option<u64> {
        let (entry, current) = self.mode_entry().ok()?;
        let mode = entry.describe(self.continuous_clock);
        let frame_length = current.frame_length.max(self.watch.held_frame);
        Some(silence_bound_ns(mode.period_ps(frame_length)))
    }

    /// Judges the receiver's frame-start count once a watch, while streaming. Returns true when it
    /// found the sensor silent and has put the driver into recovery, as a failed write would.
    ///
    /// The sensor is silent when a KNOWN count has not moved for longer than the bound
    /// ([`silence_bound_ns`]); after a restart of the sensor the first frame is also given
    /// [`FIRST_FRAME_NS`]. Nothing is judged when
    /// - the mode sends frames only on demand (`ModeEntry::free_running`),
    /// - the receiver cannot say (no link, unknown, `NOT_SUPPORTED`, a failed read) or is failing
    ///   itself (`Failed`, `Gone`): then the receiver is the failed device,
    /// - the stream has never shown a frame since `start`: a receiver with nothing to write into
    ///   counts nothing, and no frame has yet shown that this one counts,
    /// - the count went down (the receiver started again): the watch begins again.
    ///
    /// A mode change and a stop need the sensor stopped, and a stopped sensor is not judged.
    fn judge(&mut self, now_ns: u64, read: Result<Option<FrameStarts>>) -> bool {
        if now_ns < self.watch.due {
            return false;
        }
        self.watch.due = now_ns.saturating_add(RECEIVER_WATCH_NS);
        let free_running = self
            .mode_entry()
            .is_ok_and(|(entry, _)| sends_by_itself(entry));
        let receiver_failing = self._receiver.as_ref().is_some_and(|receiver| {
            matches!(receiver.health(), Health::Failed(_) | Health::Gone(_))
        });
        let count = match read {
            Ok(Some(starts)) if free_running && !receiver_failing => starts.count,
            _ => {
                self.watch.forget();
                return false;
            }
        };
        let frozen = self.watch.observe(now_ns, count);
        if frozen == 0 {
            return false;
        }
        let Some(bound) = self.silence_bound() else {
            return false;
        };
        let limit = if self.watch.advanced {
            bound
        } else if self.watch.ever {
            bound.saturating_add(FIRST_FRAME_NS)
        } else {
            return false;
        };
        if frozen <= limit {
            return false;
        }
        let attempt = self.watch.streak;
        self.watch.streak = attempt.saturating_add(1);
        self.cause = Cause::Silent(frozen / 1_000_000);
        self.state = State::Recovering { attempt, due: None };
        true
    }

    /// The receiver went while the sensor streamed, so the stream went with it. The sensor is put
    /// to standby (best effort: the bus may be the thing that failed) and is Stopped, which is what
    /// a later `select_mode` and `start` need. The driver keeps nothing else across the loss; the
    /// next start programs the whole mode again.
    fn lost_receiver(&mut self) {
        let _ = self.reg(MODE_SELECT, STANDBY);
        self.state = State::Stopped;
        self.watch = Watch::default();
        self.posts = PostRate::default();
        self.held.clear();
    }

    /// Whether a method may write to the sensor now.
    fn check_not_recovering(&self) -> Result<()> {
        if matches!(
            self.state,
            State::Recovering { .. } | State::PowerUp { .. } | State::Resetting { .. }
        ) {
            Err(Status::BUSY)
        } else {
            Ok(())
        }
    }

    /// Records a failed write. While streaming, this starts recovery.
    fn fail(&mut self, status: Status) -> Status {
        if self.state == State::Streaming {
            self.held.clear();
            self.cause = Cause::Bus;
            self.state = State::Recovering {
                attempt: 0,
                due: None,
            };
        }
        status
    }

    /// Writes the controls that are set, exposure first when the frame is shortening so a held
    /// exposure is never outside the frame between writes.
    fn write_controls(&mut self, controls: &Controls, shortening: bool) -> Result<()> {
        if shortening {
            self.write_exposure(controls.exposure)?;
            self.write_gain(controls.analogue_gain)?;
            self.write_frame_length(controls.frame_length)
        } else {
            self.write_frame_length(controls.frame_length)?;
            self.write_exposure(controls.exposure)?;
            self.write_gain(controls.analogue_gain)
        }
    }

    fn write_exposure(&mut self, exposure: Option<u32>) -> Result<()> {
        match exposure {
            Some(exposure) => self.multi(EXPOSURE, exposure, 3),
            None => Ok(()),
        }
    }

    fn write_gain(&mut self, gain: Option<u32>) -> Result<()> {
        match gain {
            Some(gain) => self.reg(ANALOGUE_GAIN, gain as u8),
            None => Ok(()),
        }
    }

    fn write_frame_length(&mut self, frame_length: Option<u32>) -> Result<()> {
        match frame_length {
            Some(frame_length) => self.multi(FRAME_LENGTH, frame_length, 2),
            None => Ok(()),
        }
    }

    /// Writes `controls` under a group hold and launches them at the next vertical blanking.
    /// A write that fails inside the group leaves the group closed and not launched, so the next
    /// group starts clean and no later write is captured by a hold that never ended.
    fn write_group(&mut self, controls: &Controls) -> Result<()> {
        self.reg(GROUP_ACCESS, GROUP_HOLD_START)?;
        let written = self
            .write_controls(controls, false)
            .and_then(|()| self.reg(GROUP_ACCESS, GROUP_HOLD_END));
        if let Err(status) = written {
            let _ = self.reg(GROUP_ACCESS, GROUP_HOLD_END);
            return Err(status);
        }
        self.reg(GROUP_ACCESS, GROUP_LAUNCH)
    }

    /// `FORMAT1` and `FORMAT2` for the flips in force.
    fn format_regs(&self, entry: &ModeEntry) -> (u8, u8) {
        let bit = |on: bool| if on { FLIP_BIT } else { 0 };
        (
            entry.window.format1 | bit(self.flip_vertical),
            entry.window.format2 | bit(self.flip_horizontal),
        )
    }

    /// Verifies the chip ID, puts the sensor in standby, and issues a software reset (`0x0103 =
    /// 0x01`). The caller must wait [`SOFT_RESET_NS`] before calling [`Self::program`].
    fn issue_reset(&mut self) -> Result<()> {
        let _ = self.mode_entry()?;
        let id = chip::read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if !CHIP_IDS.contains(&id) {
            return Err(Status::NO_DEVICE);
        }
        self.powered = true;
        self.reg(MODE_SELECT, STANDBY)?;
        self.reg(SOFT_RESET, SOFT_RESET_CMD)
    }

    /// Takes the sensor to standby, writes the whole configuration of the selected mode, and
    /// starts it streaming.
    fn program(&mut self) -> Result<()> {
        let (entry, current) = self.mode_entry()?;
        let id = chip::read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if !CHIP_IDS.contains(&id) {
            return Err(Status::NO_DEVICE);
        }
        self.powered = true;
        // The count the sensor starts from: read before the first write that can start the stream.
        self.watch.before = match self.read_starts() {
            Some(Ok(Some(starts))) => Some(starts.count),
            _ => None,
        };

        self.reg(MODE_SELECT, STANDBY)?;
        self.reg(
            MIPI_CTRL00,
            if self.continuous_clock {
                0
            } else {
                GATED_CLOCK
            },
        )?;
        for &(register, value) in COMMON {
            self.reg(register, value)?;
        }

        self.reg(PLL2_MULTIPLIER, entry.depth.pll2_multiplier)?;
        self.reg(ANA_CORE_2, entry.depth.ana_core_2)?;

        let window = &entry.window;
        self.reg(0x3778, window.analog)?;
        self.multi(0x3800, window.array[0].into(), 2)?;
        self.multi(0x3802, window.array[1].into(), 2)?;
        self.multi(0x3804, window.array[2].into(), 2)?;
        self.multi(0x3806, window.array[3].into(), 2)?;
        self.multi(0x3808, window.width.into(), 2)?;
        self.multi(0x380a, window.height.into(), 2)?;
        self.multi(0x3810, window.offset.0.into(), 2)?;
        self.multi(0x3812, window.offset.1.into(), 2)?;
        self.reg(0x3814, window.x_inc)?;
        self.reg(0x3815, window.y_inc)?;
        let (format1, format2) = self.format_regs(entry);
        self.reg(FORMAT1, format1)?;
        self.reg(FORMAT2, format2)?;
        self.reg(DIGITAL_BINNING, window.digital_binning)?;
        self.reg(0x4003, window.blc.target)?;
        self.reg(0x4008, window.blc.up.0)?;
        self.reg(0x4009, window.blc.up.1)?;
        self.reg(0x400c, window.blc.down.0)?;
        self.reg(0x400d, window.blc.down.1)?;
        self.reg(0x4507, window.blc.read_4507)?;
        self.reg(0x4509, window.blc.read_4509)?;

        let line_length = chip::line_length(self.continuous_clock);
        self.multi(LINE_LENGTH, line_length, 2)?;
        self.multi(FRAME_LENGTH, current.frame_length, 2)?;
        self.multi(EXPOSURE, current.exposure, 3)?;
        self.reg(ANALOGUE_GAIN, current.analogue_gain as u8)?;

        self.reg(FRAME_OFF_COUNT, FIRST_FRAMES_MASKED)?;
        let pattern = pattern_value(self.test_pattern);
        self.reg(TEST_PATTERN, pattern)?;

        self.reg(MODE_SELECT, STREAMING)
    }
}

impl CameraSensor for Ov9782 {
    fn info(&mut self) -> Result<SensorInfo> {
        Ok(chip::sensor_info())
    }

    fn mode(&mut self, index: u16) -> Result<Mode> {
        MODES
            .get(usize::from(index))
            .map(|entry| entry.describe(self.continuous_clock))
            .ok_or(Status::NOT_FOUND)
    }

    fn select_mode(&mut self, index: u16) -> Result<()> {
        // A stream still marked running may have lost its receiver before the watch ran: then it
        // is over, and the sensor is free to take a mode.
        if self.state == State::Streaming && self.receiver_lost() {
            self.lost_receiver();
        }
        if self.state != State::Stopped {
            return Err(Status::BUSY);
        }
        let entry = MODES.get(usize::from(index)).ok_or(Status::NOT_FOUND)?;
        self.selected = Some((index, Current::defaults(entry)));
        self.held.clear();
        Ok(())
    }

    fn selected(&mut self) -> Result<Option<u16>> {
        Ok(self.selected.map(|(index, _)| index))
    }

    fn start(&mut self) -> Result<()> {
        if self.selected.is_none() {
            return Err(Status::FAILED_PRECONDITION);
        }
        if self.state == State::Stopped {
            // Whoever starts the sensor owns it until it stops, even if this start then fails.
            self.owner = self.caller;
            self.watch = Watch::default();
            self.posts = PostRate::default();
        }
        if matches!(
            self.state,
            State::Streaming | State::PowerUp { .. } | State::Resetting { recovery: None, .. }
        ) {
            return Ok(());
        }
        self.check_not_recovering()?;
        self.discard_values();
        self.held.clear();
        if !self.powered {
            // The first start: the chip gets its power-up time before it is read (`POWER_UP_NS`).
            self.state = State::PowerUp { due: None };
            return Ok(());
        }
        // Reset the chip so stale analog/BLC state from a previous mode never carries over.
        // Ticks wait `SOFT_RESET_NS` before programming the mode registers.
        self.issue_reset()?;
        self.state = State::Resetting {
            due: None,
            recovery: None,
        };
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.owner = None;
        self.held.clear();
        if self.state == State::Stopped {
            return Ok(());
        }
        if matches!(self.state, State::PowerUp { .. }) {
            // Nothing was written: the chip was never read.
            self.state = State::Stopped;
            return Ok(());
        }
        if matches!(self.state, State::Resetting { .. }) {
            // Software reset already left the chip in standby; leave the bus alone during settle.
            self.state = State::Stopped;
            self.watch = Watch::default();
            self.posts = PostRate::default();
            return Ok(());
        }
        self.reg(MODE_SELECT, STANDBY)?;
        self.state = State::Stopped;
        self.watch = Watch::default();
        self.posts = PostRate::default();
        Ok(())
    }

    fn set_controls(&mut self, controls: Controls) -> Result<()> {
        self.posts.count(self.caller);
        let (entry, current) = self.mode_entry()?;
        self.check_not_recovering()?;
        let merged = current.merged(&controls, entry)?;
        let shortening = merged.frame_length < current.frame_length;
        let registers = registers_for(&controls, &current, &merged);
        match self.write_controls(&registers, shortening) {
            Ok(()) => {
                self.keep(merged);
                Ok(())
            }
            Err(status) => Err(self.fail(status)),
        }
    }

    fn post_values(&mut self, values: FrameValues) -> Result<()> {
        self.posts.count(self.caller);
        self.mode_entry()?;
        self.check_not_recovering()?;
        if self.state != State::Streaming {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.apply(values)
    }

    fn post_values_at(&mut self, values: FrameValues) -> Result<Landing> {
        self.posts.count(self.caller);
        self.mode_entry()?;
        self.check_not_recovering()?;
        if self.state != State::Streaming {
            return Err(Status::INVALID_ARGUMENT);
        }
        match self.post(values, true)? {
            Outcome::Known(landing) => Ok(landing),
            Outcome::Unknown => Err(Status::BUSY),
            Outcome::Unsupported => Err(Status::NOT_SUPPORTED),
        }
    }

    fn applied(&mut self) -> Result<Option<FrameValues>> {
        Ok(self.applied)
    }

    fn in_force(&mut self) -> Result<InForce> {
        Ok(match self.selected {
            Some((_, current)) => InForce {
                exposure_lines: Some(current.exposure >> EXPOSURE_FRACTION_BITS),
                analogue_gain: Some(current.analogue_gain),
                frame_length: Some(current.frame_length),
                clamped: current.clamped,
            },
            None => InForce::default(),
        })
    }

    // Each setter is a post of one control, so it lands as `post_values_at` lands it: the same
    // refusals, and the same frame.
    fn set_exposure(&mut self, lines: u32) -> Result<Landing> {
        // Clamped to the mode's limits like every control, so a huge request only has to fit the type.
        let lines = lines.min(u32::MAX >> EXPOSURE_FRACTION_BITS);
        let controls = Controls {
            exposure: Some(lines << EXPOSURE_FRACTION_BITS),
            ..Controls::default()
        };
        self.post_values_at(FrameValues {
            identity: 0,
            controls,
        })
    }

    fn set_analogue_gain(&mut self, code: u32) -> Result<Landing> {
        let controls = Controls {
            analogue_gain: Some(code),
            ..Controls::default()
        };
        self.post_values_at(FrameValues {
            identity: 0,
            controls,
        })
    }

    fn set_frame_length(&mut self, lines: u32) -> Result<Landing> {
        let controls = Controls {
            frame_length: Some(lines),
            ..Controls::default()
        };
        self.post_values_at(FrameValues {
            identity: 0,
            controls,
        })
    }

    fn post_values_for(&mut self, frame: u64, values: FrameValues) -> Result<Landing> {
        self.posts.count(self.caller);
        let (entry, current) = self.mode_entry()?;
        self.check_not_recovering()?;
        if self.state != State::Streaming {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Checked as a post is (a control the sensor lacks is refused), before anything is held.
        current.merged(&values.controls, entry)?;
        let mode = entry.describe(self.continuous_clock);
        let delays = [
            mode.exposure_delay,
            mode.gain_delay,
            mode.frame_length_delay,
        ];
        let write_in = write_frame(frame, delays, &values.controls)?;
        let in_progress = match self.probe() {
            Probe::Count(starts) => starts.count.checked_sub(1).ok_or(Status::BUSY)?,
            Probe::Unknown => return Err(Status::BUSY),
            Probe::Unsupported => return Err(Status::NOT_SUPPORTED),
        };
        if in_progress > write_in {
            // Its write frame has ended: no write lands it on `frame`.
            return Err(Status::INVALID_ARGUMENT);
        }
        if in_progress == write_in {
            return match self.post(values, true)? {
                Outcome::Known(landing) => Ok(landing),
                Outcome::Unknown => Err(Status::BUSY),
                Outcome::Unsupported => Err(Status::NOT_SUPPORTED),
            };
        }
        self.held.hold(HeldPost {
            frame,
            write_in,
            values,
        })?;
        Ok(landing_of(write_in, delays, &values.controls))
    }

    fn applied_landing(&mut self) -> Result<Option<AppliedLanding>> {
        match self.last {
            None => Ok(None),
            Some((values, Outcome::Known(landing))) => Ok(Some(AppliedLanding { values, landing })),
            Some((_, Outcome::Unknown)) => Err(Status::BUSY),
            Some((_, Outcome::Unsupported)) => Err(Status::NOT_SUPPORTED),
        }
    }

    fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<BayerOrder> {
        self.check_not_recovering()?;
        let (old_horizontal, old_vertical) = (self.flip_horizontal, self.flip_vertical);
        self.flip_horizontal = horizontal;
        self.flip_vertical = vertical;
        if let Some((index, _)) = self.selected {
            let entry = &MODES[usize::from(index)];
            let (format1, format2) = self.format_regs(entry);
            let written = self
                .reg(FORMAT1, format1)
                .and_then(|()| self.reg(FORMAT2, format2));
            if let Err(status) = written {
                self.flip_horizontal = old_horizontal;
                self.flip_vertical = old_vertical;
                return Err(self.fail(status));
            }
        }
        Ok(BAYER)
    }

    fn set_test_pattern(&mut self, code: u16) -> Result<()> {
        if usize::from(code) > TEST_PATTERNS.len() {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.check_not_recovering()?;
        match self.reg(TEST_PATTERN, pattern_value(code)) {
            Ok(()) => {
                self.test_pattern = code;
                Ok(())
            }
            Err(status) => Err(self.fail(status)),
        }
    }

    /// The kernel names this sensor only when a kernel driver binds it, and this one has none.
    fn identity(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = IDENTITY.ok_or(Status::NOT_SUPPORTED)?;
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }
}

/// The `TEST_PATTERN` register value for a contract code. Code 0 is no pattern.
fn pattern_value(code: u16) -> u8 {
    match code {
        0 => 0,
        code => TEST_PATTERNS
            .get(usize::from(code) - 1)
            .copied()
            .unwrap_or(0),
    }
}

/// One job as the consumer encoded it: exactly one `FrameValues`, with no bytes left over.
fn decode_job(job: &[u8]) -> Option<FrameValues> {
    let mut from = Reader::new(job);
    let values = FrameValues::decode(&mut from).ok()?;
    (from.remaining() == 0).then_some(values)
}

/// The `address` config, default the chip's. Its range is checked by `check_config`.
/// The bind's one ID read (see the crate notes): absent when the sensor does not acknowledge its
/// address, failed when it answers another ID, and failed on any other bus fault.
fn identify_at_bind(bus: &mut I2c, address: u8, cfg: &Config<'_>) -> Result<()> {
    match chip::read_id(bus, address) {
        Ok(id) if CHIP_IDS.contains(&id) => Ok(()),
        Ok(found) => Err(cfg.refuse(
            Status::NOT_SUPPORTED,
            RefusalKind::Failed,
            format_args!(
                "the sensor at {address:#04x} answers ID {found:#06x}, expected 0x9782 or 0x9281"
            ),
        )),
        Err(ErrorKind::Nack | ErrorKind::Timeout) => Err(cfg.refuse(
            Status::NO_DEVICE,
            RefusalKind::Absent,
            format_args!("no device at {address:#04x}: nothing answers at its address"),
        )),
        Err(kind) => Err(cfg.refuse(
            status_of(kind),
            RefusalKind::Failed,
            format_args!("the sensor at {address:#04x} did not answer its ID read"),
        )),
    }
}

fn address_from_config(cfg: &Config<'_>) -> Result<u8> {
    match cfg.get("address") {
        None => Ok(DEFAULT_ADDRESS),
        Some(ConfigValue::Int(address)) => Ok(address as u8),
        Some(_) => Err(Status::INVALID_ARGUMENT),
    }
}

/// The `continuous_clock` config, default false.
fn continuous_clock_from_config(cfg: &Config<'_>) -> Result<bool> {
    match cfg.get("continuous_clock") {
        None => Ok(false),
        Some(ConfigValue::Bool(on)) => Ok(on),
        Some(_) => Err(Status::INVALID_ARGUMENT),
    }
}
