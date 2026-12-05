//! The `camera.sensor/1` contract: an image sensor's modes and controls, in the sensor's own units.
//! Calibration, 3A and tuning belong to the caller. Lemnos carries the codes without reading them.
//!
//! Units:
//! - Sizes and crops in pixels and lines. A [`Rect`] is in pixel-array coordinates.
//! - Exposure in units of `1 / 2^exposure_fraction_bits` lines, so a sensor without fractional
//!   exposure has 0 fraction bits and counts whole lines.
//! - Frame length (VTS) in lines, line length (HTS) in pixel clocks.
//! - Gains are the sensor's register codes. [`GainRange::law`] turns a code into a gain, in both
//!   directions; see [`GainLaw`].
//! - `line_time_ps` in picoseconds, `max_fps_milli` in thousandths of a frame per second,
//!   `black_level` in codes at the mode's bit depth.
//! - The frame period of a frame `N` lines long is `N × line_time_ps + frame_offset_ps`
//!   ([`frame_period_ps`], [`Mode::period_ps`]): a sensor whose frame is exactly its lines has an
//!   offset of 0. A sensor with a per-frame line of its own length (the OV9782's global line, whose
//!   length is not its line length) reports the difference as the offset, so `(N − 1) × HTS + G`
//!   is `N × HTS + (G − HTS)`. Every rate in this contract's functions is `1e15 / period`.
//!
//! Timing. `post_values` makes one group of the controls it names. The group is launched at the
//! next vertical blanking after its last write, so a post whose launch completes during frame `F`
//! is latched at the start of frame `F + 1`. Each control then shows on frame `F + d`, where `d` is
//! that control's delay in the selected [`Mode`]: `exposure_delay`, `gain_delay` or
//! `frame_length_delay`. With the three delays equal (every sensor in the tree), a post's controls
//! show together. Lemnos never staggers: controls with unequal delays in one post show on
//! different frames, so a caller with unequal delays posts each control on its own, at the time
//! that lands it on the frame it wants. [`CameraSensor::post_values`] says where a post lands, and
//! `set_controls` writes at once, with no group and no delay.
//!
//! Frame identity. `FrameValues::identity` is opaque: Lemnos carries it and never reads it. It is
//! not put on any frame. The receivers in the tree publish identity 0 on every frame they make
//! (`rp1-csi2`, `sunxi-vin`, `k230-capture`), so a frame is named by its sequence number, counted
//! by its receiver from the receiver's start. Lemnos does not tell a caller which sequence a post
//! lands on: a sensor driver sees no frame boundary, only its own registers. A caller that needs
//! that mapping counts frames on the receiver's stream and checks it with the embedded data below.
//!
//! What `applied` answers. The last `FrameValues` a driver accepted and wrote, from `post_values`
//! (or a driver's own values stream). It is set when the group's write has completed, which is
//! before the frame the values land on, and it reports what was written, not what a frame shows.
//! `set_controls` does not change it. `None` before the first accepted post.
//!
//! Read-back. Where [`SensorInfo::embedded_data`] is [`EmbeddedData::Registers`], each frame
//! carries the register values in force for it. The receiver publishes them on its embedded stream
//! (`camera.receiver` `embedded_stream`), one buffer per frame with that frame's sequence, decoded
//! by the sensor's own library crate. A sensor with [`EmbeddedData::None`] carries nothing, and a
//! caller can only verify its posts from the frames' pixels, which Lemnos does not look at.
//!
//! Landing frame. A caller that needs the frame a post shows on asks for it with `post_values_at`,
//! and reads it back with `applied_landing`. The frame is named by the sequence the receiver's
//! frame stream gives it, which is the receiver's frame-start count from zero (see
//! `camera.receiver` `frame_starts`). The rule, with `F` the frame in which the group launch
//! completes:
//!
//! 1. Read the receiver's frame-start count before the group's writes (`before`).
//! 2. Write the group, its launch last.
//! 3. Read the count again (`after`).
//! 4. `F = after.count - 1`. If the two counts are equal, no frame started during the writes, so
//!    the launch is in `before.count - 1`, which is the same frame. If they differ, a frame started
//!    while the group was in flight, so the launch straddled a frame boundary and `F` is the later
//!    frame. Lemnos never answers the earlier one for a straddle.
//!
//! Each control posted in the group shows on `F + d`, where `d` is its delay in the mode. The
//! answer names every posted control's frame ([`Landing`]) and the latest of them. A caller
//! with no frames counted yet is refused before anything is written (`BUSY`). The answer is exact
//! unless a frame starts between the launch write returning and the second read; then the answer is
//! at most one frame late, never early. Lemnos answers `NOT_SUPPORTED` when there is no link to a
//! receiver or the receiver cannot count frame starts, and writes nothing in that case.
//!
//! Frame-addressed posts. `post_values_for` names the frame its values must first show on, as the
//! receiver's frame sequence (the count the landing rule uses). The driver holds the values and
//! writes the group itself during frame `frame - delay`, the one frame whose launch lands on
//! `frame`, so a caller that is not scheduled at that moment does not move them: it posts as soon
//! as it knows the frame. The controls a post names share one delay in the mode ([`write_frame`];
//! Lemnos never staggers). While it holds a post, the driver reads the receiver's frame-start count
//! on its own ticks, a quarter of a frame period apart, and writes as soon as it sees frame
//! `frame - delay` begin; when that frame is the one in progress at the post, it writes at once.
//! The answer is the landing that write gives when it is made in that frame. Where the values did
//! land is `applied_landing`'s once they are written: a group the driver itself could only write
//! later (its own thread held off past that whole frame) lands later, and says so there. A driver
//! holds up to [`MAX_HELD_POSTS`] posts ([`HeldPosts`]); a post for a frame already held with the
//! same write frame merges into it (each control it names replaces the held one), posts for one
//! frame whose controls have unequal delays are held apart, each written in its own write frame,
//! and one more is `BUSY`. Held posts are
//! dropped by `stop`, `start`, a mode change and a recovery, as a values ring's jobs are. Refused
//! before anything is held or written: `NOT_SUPPORTED` and `BUSY` as `post_values_at` refuses;
//! `INVALID_ARGUMENT` when the sensor is not streaming, when the controls' delays differ, and when
//! frame `frame - delay` has already ended, which is too late to land on `frame`.
//!
//! The order of calls is `select_mode`, `configure` the receiver with that mode's `link`, the
//! receiver's `start`, then `start` here. The first `drop_frames` frames after `start` are not
//! usable.

#![no_std]
#![forbid(unsafe_code)]

pub mod control;
pub mod coordinator;
pub mod timing;

#[cfg(feature = "async")]
pub use control::{AsyncBudgetCappedExposure, AsyncCameraControl, AsyncFrameRateVtsControl};
pub use control::{BudgetCappedExposure, CameraControl, FrameRateVtsControl};
pub use coordinator::{CoordinatedTransition, ExposureVtsCoordinator, TransitionOrder};
pub use timing::{
    MipiTimingError, MipiTimingMetrics, MipiTimingValidator, SensorClockProfile, SensorTimingInfo,
};

use lemnos_core::{Decode, Encode, Field, Reader, Result, Shape, Status, Writer, contract};

pub use lemnos_contract_camera_receiver::{BayerOrder, FrameStarts, LinkConfig};

/// Longest name [`CameraSensor::identity`] answers, in bytes. The same bound a receiver's `source`
/// answer has.
pub const MAX_IDENTITY_NAME: usize = lemnos_contract_camera_receiver::MAX_FEED_NAME;

/// A rectangle of the pixel array.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The law that turns a gain code into a gain. `u` is the code for a gain of one
/// ([`GainRange::unity`]), `c` a code, and the gain is the ratio the formula gives.
///
/// - [`GainLaw::Linear`]: gain = c / u. Codes are steps of a linear gain, such as `0x10` for one
///   and `0x20` for two.
/// - [`GainLaw::Reciprocal`] with `full` = N: gain = (N - u) / (N - c), which is 1 / (1 - c / N)
///   when `u` is 0. Codes approach N as the gain grows, so N must exceed every code.
/// - [`GainLaw::Decibel`] with `milli_db_per_code` = s: gain = 10^((c - u) × s / 20000). Each code
///   is s thousandths of a decibel.
///
/// Going the other way, a caller solves the formula for c. The laws are all monotonic in c, so a
/// gain between two codes is not a code: a caller picks the nearer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GainLaw {
    #[default]
    Linear,
    Reciprocal {
        full: u32,
    },
    Decibel {
        milli_db_per_code: u32,
    },
}

impl GainLaw {
    /// The law as its wire tag and parameter. A linear law's parameter is 0.
    const fn parts(self) -> (u8, u32) {
        match self {
            Self::Linear => (0, 0),
            Self::Reciprocal { full } => (1, full),
            Self::Decibel { milli_db_per_code } => (2, milli_db_per_code),
        }
    }
}

const GAIN_LAW_FIELDS: &[Field] = &[
    Field {
        name: "law",
        shape: Shape::U8,
        added: false,
    },
    Field {
        name: "param",
        shape: Shape::U32,
        added: false,
    },
];

impl Encode for GainLaw {
    const SHAPE: Shape = Shape::Record(GAIN_LAW_FIELDS);
    fn encode(&self, out: &mut Writer<'_>) -> Result<()> {
        let (tag, param) = self.parts();
        let at = out.begin_block()?;
        tag.encode(out)?;
        param.encode(out)?;
        out.end_block(at)
    }
}

impl Decode<'_> for GainLaw {
    fn decode(from: &mut Reader<'_>) -> Result<Self> {
        let mut body = from.block()?;
        let tag = u8::decode(&mut body)?;
        let param = u32::decode(&mut body)?;
        match (tag, param) {
            (0, 0) => Ok(Self::Linear),
            (1, full) if full > 0 => Ok(Self::Reciprocal { full }),
            (2, milli_db_per_code) if milli_db_per_code > 0 => {
                Ok(Self::Decibel { milli_db_per_code })
            }
            _ => Err(Status::INVALID_ARGUMENT),
        }
    }
}

/// The codes a gain takes. All zero: the sensor has no such gain.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GainRange {
    pub min: u32,
    pub max: u32,
    /// The code for a gain of one.
    pub unity: u32,
    /// The smallest step between two codes.
    pub step: u32,
    /// How a code becomes a gain. Added after the first form, and breaking: without it a code has
    /// one meaning (linear), so an older reader would misread a reciprocal or decibel sensor.
    #[added]
    #[breaking]
    pub law: GainLaw,
}

/// Whether a sensor carries its own register values in each frame, for a caller to check what a
/// frame shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum EmbeddedData {
    /// No embedded data: the receiver's embedded stream, if it has one, carries nothing.
    #[default]
    None = 0,
    /// The register values in force for each frame, in the sensor's own layout, which its library
    /// crate decodes. Carried on the receiver's embedded stream, one buffer per frame.
    Registers = 1,
}

impl Encode for EmbeddedData {
    const SHAPE: Shape = Shape::U8;
    fn encode(&self, out: &mut Writer<'_>) -> Result<()> {
        (*self as u8).encode(out)
    }
}

impl Decode<'_> for EmbeddedData {
    fn decode(from: &mut Reader<'_>) -> Result<Self> {
        match u8::decode(from)? {
            0 => Ok(Self::None),
            1 => Ok(Self::Registers),
            _ => Err(Status::INVALID_ARGUMENT),
        }
    }
}

/// The sensor as a whole.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SensorInfo {
    /// Modes, numbered from 0.
    pub modes: u16,
    pub array_width: u32,
    pub array_height: u32,
    /// Test pattern codes, numbered from 1. 0 is always no pattern.
    pub test_patterns: u16,
    /// Whether each frame carries the register values in force for it. Added after the first form:
    /// absent means `None`, which is what a sensor from before it did.
    #[added]
    pub embedded_data: EmbeddedData,
}

/// One way the sensor can run.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mode {
    /// Size, bit depth and everything the receiver needs.
    pub link: LinkConfig,
    /// The colour order with no flips. `set_flips` answers the order for other flips.
    pub bayer: BayerOrder,
    pub max_fps_milli: u32,
    pub line_time_ps: u32,
    /// Line length (HTS).
    pub line_length: u32,
    /// Frame length (VTS) limits.
    pub frame_length_min: u32,
    pub frame_length_max: u32,
    /// Smallest exposure.
    pub exposure_min: u32,
    /// Exposure may reach the frame length less this many whole lines.
    pub exposure_margin: u32,
    pub exposure_fraction_bits: u8,
    pub analogue_gain: GainRange,
    pub digital_gain: GainRange,
    /// The part of the array this mode reads.
    pub crop: Rect,
    /// Array pixels per output pixel across and down, binned or subsampled. 1 for neither.
    pub binning_x: u8,
    pub binning_y: u8,
    pub black_level: u16,
    /// Frames to discard after `start`.
    pub drop_frames: u8,
    /// Frames from a post's group latching to the first frame each control shows on, as in the
    /// module's timing rule: a control posted in frame `F` shows on frame `F + delay`.
    pub exposure_delay: u8,
    pub gain_delay: u8,
    pub frame_length_delay: u8,
    /// The readout span of one frame, in picoseconds: `active lines × line time`, computed from the
    /// sensor's clock without rounding the line time first. The frame's start stamp is the first
    /// line's readout; the frame ends at `start + readout_ps` (the last line's end, to a line of
    /// latency at the receiver's frame-end interrupt). The sensor is global shutter (OmniPixel3-GS,
    /// datasheet section 7.9): the exposure of every row starts together, but the rows are read out
    /// one line at a time, so the readout span is the rolling one. Zero: the sensor has no readout
    /// to report (a simulator).
    pub readout_ps: u64,
    /// The frame period beyond its lines: a frame `N` lines long lasts `N × line_time_ps +
    /// frame_offset_ps` picoseconds ([`frame_period_ps`]). The sensor's frame is `N - 1` lines of the
    /// line length and one line of its own length `G`, so the offset is `G` less one line length, in
    /// picoseconds. Zero when the frame is exactly its lines, which is also what a sensor from before
    /// the field reports (absent means 0). A reader that leaves it at 0 computes periods 440 to 460 ppm
    /// short on the OV9782 at 60 fps (more at shorter frames): use [`Mode::period_ps`] or the helpers.
    #[added]
    pub frame_offset_ps: u64,
}

/// The frames a post's controls first show on, as [`landing_of`] gives them. A control the post
/// does not name is `None`. `digital_gain` is `None` on every sensor in the tree, which has no
/// digital gain the contract can reach.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Landing {
    pub exposure: Option<u64>,
    pub analogue_gain: Option<u64>,
    pub digital_gain: Option<u64>,
    pub frame_length: Option<u64>,
    /// The latest of the frames above: the frame by which every value the post names is in force.
    /// When the post names no control, the frame its group launched in.
    pub latest: u64,
}

/// The last post accepted with a landing, and where it landed.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AppliedLanding {
    pub values: FrameValues,
    pub landing: Landing,
}

/// The frame a group launched in, from the receiver's frame-start counts read before and after
/// the group's writes. See the module's landing rule: the later frame when the counts differ.
///
/// `before` and `after` never decrease, so the later count is `after`. Both are taken so the rule
/// reads as written and a caller cannot skip the second read.
pub fn launch_frame(before: FrameStarts, after: FrameStarts) -> u64 {
    let counted = if before.count == after.count {
        before
    } else {
        after
    };
    counted.count.saturating_sub(1)
}

/// Where a post's controls land, for a launch in frame `frame` and the mode's delays
/// (`exposure_delay`, `gain_delay`, `frame_length_delay`). A control the post does not name has no
/// frame.
pub fn landing_of(frame: u64, delays: [u8; 3], posted: &Controls) -> Landing {
    let at = |value: Option<u32>, delay: u8| value.map(|_| frame + u64::from(delay));
    let exposure = at(posted.exposure, delays[0]);
    let analogue_gain = at(posted.analogue_gain, delays[1]);
    let frame_length = at(posted.frame_length, delays[2]);
    let latest = [exposure, analogue_gain, frame_length]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(frame);
    Landing {
        exposure,
        analogue_gain,
        digital_gain: None,
        frame_length,
        latest,
    }
}

/// The most posts a driver holds for [`CameraSensor::post_values_for`] at once.
pub const MAX_HELD_POSTS: usize = 8;

/// The frame in which a post for `frame` is written so that it first shows on `frame`: `frame - d`,
/// with `d` the one delay the posted controls share in the mode (`exposure_delay`, `gain_delay`,
/// `frame_length_delay`). `INVALID_ARGUMENT` when the post names no control with a delay, names
/// controls whose delays differ, or `frame` comes before `d` frames have passed. Digital gain has
/// no delay here and does not count.
pub fn write_frame(frame: u64, delays: [u8; 3], posted: &Controls) -> Result<u64> {
    let named = [
        posted.exposure.map(|_| delays[0]),
        posted.analogue_gain.map(|_| delays[1]),
        posted.frame_length.map(|_| delays[2]),
    ];
    let mut delay = None;
    for d in named.into_iter().flatten() {
        match delay {
            None => delay = Some(d),
            Some(shared) if shared == d => {}
            Some(_) => return Err(Status::INVALID_ARGUMENT),
        }
    }
    let delay = delay.ok_or(Status::INVALID_ARGUMENT)?;
    frame
        .checked_sub(u64::from(delay))
        .ok_or(Status::INVALID_ARGUMENT)
}

/// A post held for a frame: the frame it shows on, the frame it is written in, and its values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldPost {
    pub frame: u64,
    pub write_in: u64,
    pub values: FrameValues,
}

/// The posts a driver holds for [`CameraSensor::post_values_for`], in a fixed table: holding and
/// taking allocate nothing.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeldPosts {
    posts: [Option<HeldPost>; MAX_HELD_POSTS],
}

impl HeldPosts {
    pub const fn new() -> Self {
        Self {
            posts: [None; MAX_HELD_POSTS],
        }
    }

    /// Holds `post`. A post for a frame already held with the same write frame merges into it: each
    /// control it names replaces the held one, and its identity is the post's. Posts for one frame
    /// with different write frames (controls of unequal delays) are held apart, so each is written
    /// in its own write frame. `BUSY` when the table is full.
    pub fn hold(&mut self, post: HeldPost) -> Result<()> {
        if let Some(held) = self
            .posts
            .iter_mut()
            .flatten()
            .find(|h| h.frame == post.frame && h.write_in == post.write_in)
        {
            let (old, new) = (held.values.controls, post.values.controls);
            held.values = FrameValues {
                identity: post.values.identity,
                controls: Controls {
                    exposure: new.exposure.or(old.exposure),
                    analogue_gain: new.analogue_gain.or(old.analogue_gain),
                    digital_gain: new.digital_gain.or(old.digital_gain),
                    frame_length: new.frame_length.or(old.frame_length),
                },
            };
            return Ok(());
        }
        let free = self
            .posts
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Status::BUSY)?;
        *free = Some(post);
        Ok(())
    }

    /// Takes the held post due soonest whose write frame is at or before `current`, the frame in
    /// progress: the one to write now. `None` when none is due.
    pub fn take_due(&mut self, current: u64) -> Option<HeldPost> {
        let due = self
            .posts
            .iter_mut()
            .filter(|slot| slot.is_some_and(|h| h.write_in <= current))
            .min_by_key(|slot| slot.map_or(u64::MAX, |h| h.write_in))?;
        due.take()
    }

    /// Whether no post is held.
    pub fn is_empty(&self) -> bool {
        self.posts.iter().all(Option::is_none)
    }

    /// Drops every held post.
    pub fn clear(&mut self) {
        self.posts = [None; MAX_HELD_POSTS];
    }
}

/// Values to change. `None` leaves one as it is.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Controls {
    pub exposure: Option<u32>,
    pub analogue_gain: Option<u32>,
    pub digital_gain: Option<u32>,
    pub frame_length: Option<u32>,
}

/// The control values in force for the selected mode, as the driver holds them, for a caller to
/// show. Exposure is in whole lines (the sub-line part is not shown), analogue gain is its code,
/// and frame length is in lines. Each is `None` where the driver holds no value: before a mode is
/// selected, all three are.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct InForce {
    pub exposure_lines: Option<u32>,
    pub analogue_gain: Option<u32>,
    pub frame_length: Option<u32>,
    /// Which controls the last request had clamped to the selected mode's limits: the `CLAMP_*` bits.
    /// A request outside the limits is applied at the nearest limit, never refused (the reply is the
    /// values in force, so the caller reads what was applied and why it differs from what it asked).
    pub clamped: u8,
}

/// `InForce::clamped` bit: the exposure was clamped, to the shortest exposure or to the longest the
/// frame allows (its frame length less the margin), either by the request or by a shorter frame.
pub const CLAMP_EXPOSURE: u8 = 1;
/// `InForce::clamped` bit: the analogue gain was clamped to the mode's gain range.
pub const CLAMP_ANALOGUE_GAIN: u8 = 2;
/// `InForce::clamped` bit: the frame length was clamped to the mode's frame length range, which fixes the
/// rate's ceiling and floor: a rate above the ceiling asks for a frame below the minimum, and below the
/// floor for one above the maximum.
pub const CLAMP_FRAME_LENGTH: u8 = 4;

/// Controls for one frame and the caller's name for that frame.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameValues {
    pub identity: u64,
    pub controls: Controls,
}

#[contract("camera.sensor", version = 1, kind = "camera")]
pub trait CameraSensor {
    #[method(1)]
    #[reads]
    fn info(&mut self) -> Result<SensorInfo>;
    /// `NOT_FOUND` past the last mode.
    #[method(2)]
    #[reads]
    fn mode(&mut self, index: u16) -> Result<Mode>;
    /// `NOT_FOUND` past the last mode. `BUSY` while streaming.
    #[method(3)]
    fn select_mode(&mut self, index: u16) -> Result<()>;
    /// The selected mode, or `None` before one is selected.
    #[method(4)]
    #[reads]
    fn selected(&mut self) -> Result<Option<u16>>;
    /// Starts the frames. `FAILED_PRECONDITION` before a mode is selected: selecting one is the step
    /// the caller takes first.
    #[method(5)]
    fn start(&mut self) -> Result<()>;
    #[method(6)]
    fn stop(&mut self) -> Result<()>;
    /// Writes `controls` at once. A value outside the selected mode's limits is applied at the nearest
    /// limit and reported by `in_force` (its `clamped` bits), not refused. `FAILED_PRECONDITION` when no
    /// mode is selected (nothing is written); `INVALID_ARGUMENT` when a control the sensor does not have
    /// (digital gain) is set.
    #[method(7)]
    fn set_controls(&mut self, controls: Controls) -> Result<()>;
    /// Posts values as one group, with group hold where the sensor has it. Each control shows on
    /// the frame its delay in [`Mode`] gives (see the module's timing rule); with equal delays they
    /// show together. `BUSY` while earlier values wait to be written. The post is recorded for
    /// `applied_landing`, with the landing read for it when the receiver can count frame starts.
    #[method(8)]
    fn post_values(&mut self, values: FrameValues) -> Result<()>;
    /// The values last accepted and written by `post_values`, or `None` before any. Not what a
    /// frame shows: see the module's read-back rule.
    #[method(9)]
    #[reads]
    fn applied(&mut self) -> Result<Option<FrameValues>>;
    /// Flips the readout and answers the colour order that results.
    #[method(10)]
    fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<BayerOrder>;
    /// 0 turns the pattern off. `INVALID_ARGUMENT` past [`SensorInfo::test_patterns`].
    #[method(11)]
    fn set_test_pattern(&mut self, code: u16) -> Result<()>;
    /// The sensor's name as the kernel knows it, where the kernel knows it at all: the name a
    /// receiver's `source` answers for this sensor. Written as UTF-8 into `into`, returning its
    /// length; `into` holds at least [`MAX_IDENTITY_NAME`] bytes. `NOT_SUPPORTED` when no kernel
    /// names this sensor, which is unknown and never matches.
    #[added]
    #[method(12)]
    #[reads]
    fn identity(&mut self, #[out(text)] into: &mut [u8]) -> Result<usize>;
    /// Posts values as [`CameraSensor::post_values`] does, and answers where they land: the frame
    /// each posted control first shows on, by the landing rule in the module docs. Refused before
    /// anything is written: `NOT_SUPPORTED` with no link to a receiver that counts frame starts,
    /// and `BUSY` while no frame start has been counted since the receiver's `start`. Other
    /// refusals are those of `post_values`.
    #[added]
    #[method(13)]
    fn post_values_at(&mut self, values: FrameValues) -> Result<Landing>;
    /// The last post accepted by either `post_values` or `post_values_at`, with its values as
    /// posted and where it landed, or `None` before any post. `BUSY` when that post was made before
    /// any frame start had been counted, so its landing is not known. `NOT_SUPPORTED` when there
    /// was no link to a receiver that counts frame starts, so no landing was ever read for it.
    #[added]
    #[method(14)]
    #[reads]
    fn applied_landing(&mut self) -> Result<Option<AppliedLanding>>;
    /// The control values in force, as [`InForce`] says. A zero-argument read, so a caller can
    /// show them without a post.
    #[added]
    #[method(15)]
    #[reads]
    fn in_force(&mut self) -> Result<InForce>;
    /// Sets the exposure to `lines` whole lines, posted as [`CameraSensor::post_values_at`] posts
    /// it: the answer is the frame it lands on, by the landing rule in the module docs. Refused
    /// as `post_values_at` is, and `INVALID_ARGUMENT` when the sensor is not streaming, since a
    /// value set while stopped lands on no frame.
    #[added]
    #[method(16)]
    fn set_exposure(&mut self, lines: u32) -> Result<Landing>;
    /// Sets the analogue gain to `code`, landing as [`CameraSensor::set_exposure`] does.
    #[added]
    #[method(17)]
    fn set_analogue_gain(&mut self, code: u32) -> Result<Landing>;
    /// Sets the frame length to `lines`, landing as [`CameraSensor::set_exposure`] does.
    #[added]
    #[method(18)]
    fn set_frame_length(&mut self, lines: u32) -> Result<Landing>;
    /// Posts values for frame `frame` (the receiver's frame sequence): the driver holds them and
    /// writes them itself during frame `frame - delay`, so they first show on `frame` however late
    /// the caller is scheduled (see the module's frame-addressed posts). Answers where the write
    /// lands when it is made in that frame; `applied_landing` says where it did once it is
    /// written. Refused before anything is held or written: `NOT_SUPPORTED` with no link to a
    /// receiver that counts frame starts; `BUSY` while no frame start has been counted, and when
    /// [`MAX_HELD_POSTS`] are held; `INVALID_ARGUMENT` when the sensor is not streaming, when the
    /// posted controls' delays differ, and when frame `frame - delay` has already ended. Other
    /// refusals are those of `post_values`.
    #[added]
    #[method(19)]
    fn post_values_for(&mut self, frame: u64, values: FrameValues) -> Result<Landing>;
}

/// What a sensor's bind found about the board's `link` to its receiver. Three answers, and only
/// `Confirmed` is a pass: a consumer must not read `Unknown` as one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkCheck {
    /// The board's link and the receiver agree: the receiver names this sensor, or it cannot say
    /// what is wired to its input (`NOT_SUPPORTED`) and the link the board states stands.
    Confirmed,
    /// Not confirmed and not refuted; the reason says why.
    Unknown(&'static str),
    /// The linked receiver is not the one wired to this sensor; the reason says how.
    Mismatch(&'static str),
}

/// Checks a sensor's board link against what its linked receiver answers to `source`. Called only
/// when the board's `link` names this receiver: with no link there is nothing to confirm.
///
/// `answer` is that reply: the name it gave (empty for nothing wired), or the status it refused
/// with. `NOT_SUPPORTED` means the receiver cannot describe its input, so it cannot contradict the
/// link the board states: the link stands ([`LinkCheck::Confirmed`]). A refusal other than
/// `NOT_SUPPORTED` is returned as is: the receiver could not be asked, so the bind is retried and
/// nothing is concluded. `identity` is this sensor's own name as the kernel knows it, `None` when
/// no kernel names it.
pub fn check_link(answer: Result<&[u8]>, identity: Option<&[u8]>) -> Result<LinkCheck> {
    let name = match answer {
        Ok(name) => name,
        Err(Status::NOT_SUPPORTED) => return Ok(LinkCheck::Confirmed),
        Err(status) => return Err(status),
    };
    if name.is_empty() {
        return Ok(LinkCheck::Mismatch(
            "the linked receiver has nothing wired to its input",
        ));
    }
    Ok(match identity {
        None => LinkCheck::Unknown("the kernel does not name this sensor"),
        Some(own) if own == name => LinkCheck::Confirmed,
        Some(_) => LinkCheck::Mismatch("the linked receiver is fed by another sensor"),
    })
}

/// The frame period, in picoseconds, of a frame `lines` long on a sensor whose line time is
/// `line_time_ps` and whose frame carries `offset_ps` beyond its lines: `lines × line_time_ps +
/// offset_ps`. This is the one period: [`Mode::period_ps`], the rate functions below, the rate proof,
/// the simulated sensor's frame clock and a driver's own bounds (a silence watch's, for one) all take
/// it, so no caller multiplies a line time by a frame length itself.
pub fn frame_period_ps(line_time_ps: u32, offset_ps: u64, lines: u32) -> u128 {
    u128::from(line_time_ps) * u128::from(lines) + u128::from(offset_ps)
}

impl Mode {
    /// The frame period in picoseconds of a frame `lines` long in this mode ([`frame_period_ps`]).
    pub fn period_ps(&self, lines: u32) -> u128 {
        frame_period_ps(self.line_time_ps, self.frame_offset_ps, lines)
    }
}

/// The frame rate, in thousandths of a frame per second, of a frame `lines` long: `1e15 / period`,
/// rounded to the nearest, with the period from [`frame_period_ps`]. `None` when the period is zero.
pub fn fps_milli_of(line_time_ps: u32, offset_ps: u64, lines: u32) -> Option<u32> {
    let period = frame_period_ps(line_time_ps, offset_ps, lines);
    if period == 0 {
        return None;
    }
    let rate = (1_000_000_000_000_000u128 + period / 2) / period;
    u32::try_from(rate).ok()
}

/// The frame length in lines, within `min..=max`, whose rate ([`fps_milli_of`]) is nearest to
/// `asked_milli`, and that rate. The period that gives the asked rate is `1e15 / asked_milli`; its
/// lines are that less the offset, over the line time, and the whole neighbours of that count are
/// tried with the ends of the range. A frame is a whole number of lines, so the rate steps by about
/// `fps / lines` at each line: the caller sees the residual in the answer, not a hidden one. A tie
/// goes to the longer frame (the lower rate). `None` when the asked rate or the line time is zero,
/// or the range is empty.
pub fn frame_length_for_fps_milli(
    line_time_ps: u32,
    offset_ps: u64,
    min: u32,
    max: u32,
    asked_milli: u32,
) -> Option<(u32, u32)> {
    if asked_milli == 0 || line_time_ps == 0 || min == 0 || min > max {
        return None;
    }
    let target = 1_000_000_000_000_000u128 / u128::from(asked_milli);
    let exact = target.saturating_sub(u128::from(offset_ps)) / u128::from(line_time_ps);
    let near = u32::try_from(exact).unwrap_or(u32::MAX);
    let mut best: Option<(u32, u32)> = None;
    for lines in [near, near.saturating_add(1), min, max] {
        let lines = lines.clamp(min, max);
        let Some(rate) = fps_milli_of(line_time_ps, offset_ps, lines) else {
            continue;
        };
        let miss = rate.abs_diff(asked_milli);
        let better = match best {
            None => true,
            Some((best_lines, best_rate)) => {
                let best_miss = best_rate.abs_diff(asked_milli);
                miss < best_miss || (miss == best_miss && lines > best_lines)
            }
        };
        if better {
            best = Some((lines, rate));
        }
    }
    best
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    #[test]
    fn a_mode_period_is_its_line_time_times_the_frame_length() {
        let mode = Mode {
            line_time_ps: 8_333_333,
            ..Mode::default()
        };
        assert_eq!(mode.period_ps(1000), 8_333_333_000);
        assert_eq!(mode.period_ps(1000), frame_period_ps(8_333_333, 0, 1000));
        // The rate of that period is the rate the rate functions report for the same lines.
        assert_eq!(fps_milli_of(8_333_333, 0, 1000), Some(120_000));
    }

    #[test]
    fn the_rate_of_a_frame_is_rounded_to_the_nearest_milli_fps() {
        // 765 cycles at 96 MHz, 910 lines (the board's 137.901 fps mode).
        assert_eq!(fps_milli_of(7_968_750, 0, 910), Some(137_901));
        // 2092 lines: 59.9858 fps, delivered as 59 986 milli-fps.
        assert_eq!(fps_milli_of(7_968_750, 0, 2092), Some(59_986));
        assert_eq!(fps_milli_of(0, 0, 910), None);
    }

    #[test]
    fn a_requested_rate_takes_the_nearest_whole_line_count() {
        // 60 fps at 7968.75 ns a line: 2091 lines is 60.0145, 2092 is 59.9858; 2092 is nearer.
        assert_eq!(
            frame_length_for_fps_milli(7_968_750, 0, 800, 4000, 60_000),
            Some((2092, 59_986))
        );
        // 120 fps: 1045 lines is 120.09, 1046 is 119.97; 1046 is nearer.
        assert_eq!(
            frame_length_for_fps_milli(7_968_750, 0, 800, 4000, 120_000),
            Some((1046, 119_972))
        );
    }

    #[test]
    fn the_step_is_the_rate_over_the_lines_and_the_range_is_respected() {
        // One line at 60 fps is about 29 milli-fps; at 120 fps about 115 milli-fps.
        let at = |asked| frame_length_for_fps_milli(7_968_750, 0, 800, 4000, asked).unwrap();
        let (l60, r60) = at(60_000);
        let (l61, r61) = at(60_000 + 30);
        assert!(r60.abs_diff(r61) > 0 && l61 < l60);
        assert!(r60.abs_diff(59_986) <= 1);
        // A rate above the fastest frame is answered with the shortest frame, and says so.
        assert_eq!(
            frame_length_for_fps_milli(7_968_750, 0, 800, 1000, 500_000),
            Some((800, fps_milli_of(7_968_750, 0, 800).unwrap()))
        );
        assert_eq!(
            frame_length_for_fps_milli(7_968_750, 0, 900, 800, 60_000),
            None
        );
    }

    /// With the frame's offset (1456 system clocks less HTS 765, at 96 MHz, gated), the asked 60 fps is the
    /// frame of 2091 lines: 2092 would give 59 960, 2091 gives 59 989, and the asked 60 000 is nearest 59 989
    /// (one line steps the rate by about 28 milli-fps here). Without the offset the answer was 2092.
    #[test]
    fn a_frame_with_an_offset_asks_for_its_own_period() {
        let line = 7_968_750;
        let offset = 7_197_916;
        let (lines, rate) = frame_length_for_fps_milli(line, offset, 910, 52_340, 60_000).unwrap();
        assert_eq!(lines, 2091);
        assert_eq!(fps_milli_of(line, offset, 2091), Some(rate));
        assert_eq!(rate, 59_989);
        assert_eq!(fps_milli_of(line, offset, 2092), Some(59_960));
        let mode = Mode {
            line_time_ps: line,
            frame_offset_ps: offset,
            ..Mode::default()
        };
        assert_eq!(mode.period_ps(2092), 2092 * 7_968_750 + 7_197_916);
        assert_eq!(mode.period_ps(2092), frame_period_ps(line, offset, 2092));
        // A mode that reports no offset has the period of its lines, as before the field.
        let none = Mode {
            frame_offset_ps: 0,
            ..mode
        };
        assert_eq!(none.period_ps(2092), 2092 * 7_968_750);
    }
}
