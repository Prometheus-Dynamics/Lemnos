//! The synthetic sensor: a `camera.sensor/1` driver over no hardware, whose modes, delays and
//! colour response are data a test sets, and whose frames the receiver stand-in renders from the
//! codes in force on each frame.
//!
//! # What it is
//!
//! [`SynthSensor`] is the data: the modes ([`SynthMode`]: size, line time, top rate), the three
//! delays (exposure, analogue gain, frame length; 2 / 1 / 2 by default, 0 refused), the per-colour
//! sensitivity and the scene ([`SynthScene`]). [`SynthDriver`] (`synth-sensor`) serves the contract
//! from it, with the same rules the board's sensor drivers keep: clamping to the mode's limits with
//! the `CLAMP_*` bits, the landing rule read from the linked receiver's frame-start count, posts
//! held for a frame (`post_values_for`) and written in the frame `frame - delay`.
//!
//! The codes it writes go to the camera's state on the chain ([`SynthState`]) as a register write
//! would: each write is kept with the first frame it is in force on. A group written while frame `F`
//! is being made shows on `F + delay` (the module's timing rule), a `set_controls` write on the next
//! frame to start. The receiver stand-in asks the state for the codes in force on each frame it
//! makes ([`SynthState::begin_frame`]), keeps them for read-back (the last [`KEEP_FRAMES`] frames),
//! and renders the frame from them.
//!
//! # Units
//!
//! - Exposure in sixteenths of a line (4 fraction bits): at least [`EXPOSURE_MIN`], at most the
//!   frame length less [`EXPOSURE_MARGIN`] lines.
//! - Analogue gain a linear code, [`GAIN_MIN`] to [`GAIN_MAX`], [`GAIN_UNITY`] for 1x, step 1. No
//!   digital gain: a post that sets one is refused.
//! - Frame length in lines, from the mode's minimum (the whole line count whose rate is nearest the
//!   mode's top rate) to [`FRAME_LENGTH_MAX`]. The period is the frame length times the line time.
//!
//! # The rendering law
//!
//! A frame is raw10 RGGB, packed four samples in five bytes (MIPI RAW10, `pRAA`), `stride` bytes a
//! line as the receiver's layout says. The code at column `x`, row `y` of colour `c` is
//!
//! ```text
//! code = clamp(round(BLACK + light(x, y) × sensitivity(c) × 0.5 × (exposure_us / 10000) × gain × (1023 − BLACK)), 0, 1023)
//! ```
//!
//! with [`BLACK`] 64, `exposure_us` the exposure code over 16 times the line time, and `gain` the
//! analogue gain code over 16. At 10 ms and 1x a light of 1.0 at a sensitivity of 1.0 sits halfway
//! between black and full scale. The default sensitivities are R 0.9, G 1.0, B 0.8. The scene is
//! [`SynthScene::Flat`] (one light everywhere) or [`SynthScene::Pattern`] (a ramp `(x + 0.5) / width`
//! across, times 1.0 and 0.6 on alternating bands of eight rows). Test patterns and flips do not
//! change the picture; a flip changes the colour order the driver answers.

use std::collections::{BTreeMap, VecDeque};

use lemnos_contract_camera_receiver::{BayerOrder, CameraReceiver, FrameStarts, LinkConfig};
use lemnos_contract_camera_sensor::{
    AppliedLanding, CLAMP_ANALOGUE_GAIN, CLAMP_EXPOSURE, CLAMP_FRAME_LENGTH, CameraSensor,
    Controls, EmbeddedData, FrameValues, GainLaw, GainRange, HeldPost, HeldPosts, InForce, Landing,
    Mode, Rect, SensorInfo, fps_milli_of, landing_of, launch_frame, write_frame,
};
use lemnos_core::{Config, ConfigError, Dev, Health, Key, Kind, Lifecycle, Result, Status, driver};

use crate::chain::{Home, SensorFault};

/// The black level, in 10-bit codes.
pub const BLACK: u16 = 64;
/// Full scale, in 10-bit codes.
pub const FULL_SCALE: u16 = 1023;
/// The exposure's fraction bits: exposure is counted in sixteenths of a line.
pub const EXPOSURE_FRACTION_BITS: u8 = 4;
/// The shortest exposure, in sixteenths of a line (one line).
pub const EXPOSURE_MIN: u32 = 16;
/// The exposure may reach the frame length less this many lines.
pub const EXPOSURE_MARGIN: u32 = 25;
/// The analogue gain's codes: 16 is 1x, linear, step 1.
pub const GAIN_MIN: u32 = 16;
pub const GAIN_MAX: u32 = 255;
pub const GAIN_UNITY: u32 = 16;
/// The longest frame, in lines.
pub const FRAME_LENGTH_MAX: u32 = 52_000;
/// The line time of the default modes but the fastest, in ps (9.1 µs).
pub const LINE_TIME_PS: u32 = 9_100_000;
/// The pixel clock a line length is counted in (160 MHz: 1456 clocks in 9.1 µs).
pub const PIXEL_CLOCK_HZ: u64 = 160_000_000;
/// Frames whose codes in force are kept for read-back.
pub const KEEP_FRAMES: usize = 16;
/// Writes kept per lane that are not yet the oldest in force.
const LANE_KEEP: usize = 64;
/// Frames to discard after `start`.
pub const DROP_FRAMES: u8 = 2;
/// Test patterns, numbered from 1. They do not change the frames.
pub const TEST_PATTERNS: u16 = 3;
/// How often a driver holding posts reads the receiver's count, at least (ns).
const HELD_POLL_MIN_NS: u64 = 200_000;

/// One mode: its size, its line time and its top rate. The frame length's minimum is the whole
/// line count whose rate is nearest the top rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SynthMode {
    pub width: u32,
    pub height: u32,
    pub line_time_ps: u32,
    pub max_fps_milli: u32,
}

impl SynthMode {
    /// A mode at the default line time (9.1 µs).
    #[must_use]
    pub const fn new(width: u32, height: u32, max_fps_milli: u32) -> Self {
        Self {
            width,
            height,
            line_time_ps: LINE_TIME_PS,
            max_fps_milli,
        }
    }

    /// The shortest frame, in lines: the whole count nearest the top rate's period, and never
    /// shorter than the active lines plus the exposure margin.
    #[must_use]
    pub fn frame_length_min(&self) -> u32 {
        let period = 1_000_000_000_000_000u128 / u128::from(self.max_fps_milli.max(1));
        let line = u128::from(self.line_time_ps.max(1));
        let lines = u32::try_from((period + line / 2) / line).unwrap_or(FRAME_LENGTH_MAX);
        let floor = (self.height + 1).clamp(EXPOSURE_MARGIN + 1, FRAME_LENGTH_MAX);
        lines.clamp(floor, FRAME_LENGTH_MAX)
    }

    /// The mode as the contract describes it, with the sensor's delays.
    #[must_use]
    pub fn describe(&self, delays: [u8; 3]) -> Mode {
        let min = self.frame_length_min();
        let pixel_rate_hz = u64::from(self.width)
            * u64::from(self.height)
            * u64::from(fps_milli_of(self.line_time_ps, 0, min).unwrap_or(0))
            / 1000;
        Mode {
            link: LinkConfig {
                lanes: 2,
                virtual_channel: 0,
                data_type: 0x2b,
                bit_depth: 10,
                continuous_clock: false,
                width: self.width,
                height: self.height,
                pixel_rate_hz,
                link_rate_mbps: u32::try_from((pixel_rate_hz * 10 / 2).div_ceil(1_000_000))
                    .unwrap_or(u32::MAX)
                    .max(1),
            },
            bayer: BayerOrder::Rggb,
            max_fps_milli: fps_milli_of(self.line_time_ps, 0, min).unwrap_or(0),
            line_time_ps: self.line_time_ps,
            line_length: u32::try_from(
                u64::from(self.line_time_ps) * PIXEL_CLOCK_HZ / 1_000_000_000_000,
            )
            .unwrap_or(u32::MAX),
            frame_length_min: min,
            frame_length_max: FRAME_LENGTH_MAX,
            exposure_min: EXPOSURE_MIN,
            exposure_margin: EXPOSURE_MARGIN,
            exposure_fraction_bits: EXPOSURE_FRACTION_BITS,
            analogue_gain: GainRange {
                min: GAIN_MIN,
                max: GAIN_MAX,
                unity: GAIN_UNITY,
                step: 1,
                law: GainLaw::Linear,
            },
            digital_gain: GainRange::default(),
            crop: Rect {
                x: 0,
                y: 0,
                width: self.width,
                height: self.height,
            },
            binning_x: 1,
            binning_y: 1,
            black_level: BLACK,
            drop_frames: DROP_FRAMES,
            exposure_delay: delays[0],
            gain_delay: delays[1],
            frame_length_delay: delays[2],
            readout_ps: u64::from(self.height) * u64::from(self.line_time_ps),
            frame_offset_ps: 0,
        }
    }

    /// The longest exposure a frame `frame_length` lines long allows, in sixteenths of a line.
    #[must_use]
    pub fn exposure_max(frame_length: u32) -> u32 {
        frame_length.saturating_sub(EXPOSURE_MARGIN).max(1) << EXPOSURE_FRACTION_BITS
    }
}

/// What the frames show.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SynthScene {
    /// One light everywhere.
    Flat(f64),
    /// A ramp `(x + 0.5) / width` across, times 1.0 and 0.6 on alternating bands of eight rows.
    Pattern,
}

impl SynthScene {
    /// The light at column `x`, row `y` of a frame `width` wide.
    #[must_use]
    pub fn light(&self, x: u32, y: u32, width: u32) -> f64 {
        match *self {
            Self::Flat(light) => light,
            Self::Pattern => {
                let ramp = (f64::from(x) + 0.5) / f64::from(width.max(1));
                let band = if (y / 8).is_multiple_of(2) { 1.0 } else { 0.6 };
                ramp * band
            }
        }
    }
}

/// The sensor as data: its modes, delays, colour response and scene.
#[derive(Clone, Debug, PartialEq)]
pub struct SynthSensor {
    modes: Vec<SynthMode>,
    delays: [u8; 3],
    /// Red, green, blue.
    sensitivity: [f64; 3],
    scene: SynthScene,
}

impl Default for SynthSensor {
    /// The modes the consumer's tests use: 320 x 40 at 120 fps, 640 x 40 at 60, 320 x 40 at 240
    /// (line time 9.1 µs), and 320 x 40 at 259.787 fps (1000 lines of 3.849307 µs). Delays 2 / 1 /
    /// 2, sensitivities R 0.9, G 1.0, B 0.8, the pattern scene.
    fn default() -> Self {
        Self {
            modes: vec![
                SynthMode::new(320, 40, 120_000),
                SynthMode::new(640, 40, 60_000),
                SynthMode::new(320, 40, 240_000),
                SynthMode {
                    width: 320,
                    height: 40,
                    line_time_ps: 3_849_307,
                    max_fps_milli: 259_787,
                },
            ],
            delays: [2, 1, 2],
            sensitivity: [0.9, 1.0, 0.8],
            scene: SynthScene::Pattern,
        }
    }
}

impl SynthSensor {
    /// Replaces the modes.
    ///
    /// # Errors
    /// No mode; a width that is not a multiple of four (four samples pack in five bytes), a zero
    /// height, line time or rate.
    pub fn modes(mut self, modes: Vec<SynthMode>) -> std::result::Result<Self, String> {
        if modes.is_empty() {
            return Err("a synthetic sensor needs at least one mode".to_string());
        }
        for (i, m) in modes.iter().enumerate() {
            if m.width == 0 || !m.width.is_multiple_of(4) {
                return Err(format!(
                    "mode {i}: width {} is not a multiple of 4",
                    m.width
                ));
            }
            if m.height == 0 || m.line_time_ps == 0 || m.max_fps_milli == 0 {
                return Err(format!(
                    "mode {i}: height, line time and rate must be above 0"
                ));
            }
        }
        self.modes = modes;
        Ok(self)
    }

    /// Sets the delays: exposure, analogue gain, frame length, in frames.
    ///
    /// # Errors
    /// A delay of 0: a value written in a frame cannot show on that frame.
    pub fn delays(mut self, delays: [u8; 3]) -> std::result::Result<Self, String> {
        if delays.contains(&0) {
            return Err(format!("delays {delays:?}: a delay of 0 is refused"));
        }
        self.delays = delays;
        Ok(self)
    }

    /// Sets the sensitivity of red, green and blue.
    #[must_use]
    pub fn sensitivity(mut self, rgb: [f64; 3]) -> Self {
        self.sensitivity = rgb;
        self
    }

    /// Sets the scene.
    #[must_use]
    pub fn scene(mut self, scene: SynthScene) -> Self {
        self.scene = scene;
        self
    }

    #[must_use]
    pub fn mode_list(&self) -> &[SynthMode] {
        &self.modes
    }

    #[must_use]
    pub fn delay_list(&self) -> [u8; 3] {
        self.delays
    }

    /// The code at column `x`, row `y` for the codes in force: the rendering law.
    #[must_use]
    pub fn code(&self, codes: &Codes, line_time_ps: u32, x: u32, y: u32, width: u32) -> u16 {
        let colour = match (y % 2, x % 2) {
            (0, 0) => 0,
            (1, 1) => 2,
            _ => 1,
        };
        let exposure_us = f64::from(codes.exposure) / 16.0 * f64::from(line_time_ps) / 1e6;
        let gain = f64::from(codes.analogue_gain) / f64::from(GAIN_UNITY);
        let signal = self.scene.light(x, y, width)
            * self.sensitivity[colour]
            * 0.5
            * (exposure_us / 10_000.0)
            * gain
            * f64::from(FULL_SCALE - BLACK);
        (f64::from(BLACK) + signal)
            .round()
            .clamp(0.0, f64::from(FULL_SCALE)) as u16
    }
}

/// The codes in force on one frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Codes {
    /// Sixteenths of a line.
    pub exposure: u32,
    /// The analogue gain code (16 is 1x).
    pub analogue_gain: u32,
    /// Lines.
    pub frame_length: u32,
}

/// One control's writes, by the first frame each is in force on.
#[derive(Clone, Debug, Default)]
struct Lane {
    /// The write in force before any kept below.
    base: u32,
    /// (first frame in force, code), in the order written.
    writes: VecDeque<(u64, u32)>,
    last: Option<u32>,
}

impl Lane {
    fn reset(&mut self, code: u32) {
        self.base = code;
        self.writes.clear();
    }

    fn write(&mut self, from: u64, code: u32) {
        if self.writes.len() >= LANE_KEEP
            && let Some((_, oldest)) = self.writes.pop_front()
        {
            self.base = oldest;
        }
        self.writes.push_back((from, code));
        self.last = Some(code);
    }

    /// The code in force on frame `k`: of the writes in force by then, the one with the latest
    /// first frame, the later written on a tie. Writes that can no longer be in force on a frame
    /// at or after `k` are folded into the base.
    fn at(&mut self, k: u64) -> u32 {
        let mut best: Option<(u64, u32)> = None;
        for &(from, code) in &self.writes {
            if from <= k && best.is_none_or(|(b, _)| from >= b) {
                best = Some((from, code));
            }
        }
        if let Some((from, code)) = best {
            self.writes.retain(|&(f, _)| f > from);
            self.base = code;
        }
        self.base
    }

    fn peek(&self, k: u64) -> u32 {
        let mut best: Option<(u64, u32)> = None;
        for &(from, code) in &self.writes {
            if from <= k && best.is_none_or(|(b, _)| from >= b) {
                best = Some((from, code));
            }
        }
        best.map_or(self.base, |(_, code)| code)
    }
}

/// One synthetic camera's state on its chain: what the driver wrote and the receiver reads.
#[derive(Clone, Debug)]
pub struct SynthState {
    pub sensor: SynthSensor,
    /// The selected mode.
    pub selected: Option<u16>,
    /// Streaming, and when it started (ns on the chain's clock).
    pub streaming: bool,
    pub started_at: u64,
    /// Frames the receiver has begun since the sensor started.
    pub frames: u64,
    lanes: [Lane; 3],
    writes: u64,
    kept: BTreeMap<u64, Codes>,
    pub test_pattern: u16,
    /// The camera's own next sensor start on its chain's clock (on demand): each camera keeps its
    /// own, so two cameras on one chain each run at their own period.
    schedule: Option<u64>,
}

impl SynthState {
    #[must_use]
    pub fn new(sensor: SynthSensor) -> Self {
        Self {
            sensor,
            selected: None,
            streaming: false,
            started_at: 0,
            frames: 0,
            lanes: Default::default(),
            writes: 0,
            kept: BTreeMap::new(),
            test_pattern: 0,
            schedule: None,
        }
    }

    /// The camera's next start, `period` after `now` if it has none yet.
    pub fn peek_start(&mut self, now: u64, period: u64) -> u64 {
        *self.schedule.get_or_insert(now + period)
    }

    /// Takes the camera's next start: its schedule moves on by `period`.
    pub fn take_start(&mut self, now: u64, period: u64) -> u64 {
        let at = self.peek_start(now, period);
        self.schedule = Some(at + period);
        at
    }

    /// Forgets the schedule: the next start is a period after the clock.
    pub fn reset_schedule(&mut self) {
        self.schedule = None;
    }

    /// The selected mode's data.
    #[must_use]
    pub fn mode(&self) -> Option<SynthMode> {
        self.selected
            .and_then(|i| self.sensor.modes.get(usize::from(i)).copied())
    }

    /// The codes a mode starts with: the shortest frame, the longest exposure it allows, 1x.
    fn defaults(mode: &SynthMode) -> Codes {
        let frame_length = mode.frame_length_min();
        Codes {
            exposure: SynthMode::exposure_max(frame_length),
            analogue_gain: GAIN_UNITY,
            frame_length,
        }
    }

    /// A mode is selected: its codes are the defaults, and nothing is pending.
    fn select(&mut self, index: u16) -> Codes {
        self.selected = Some(index);
        let codes = self.mode().map(|m| Self::defaults(&m)).unwrap_or_default();
        self.lanes[0].reset(codes.exposure);
        self.lanes[1].reset(codes.analogue_gain);
        self.lanes[2].reset(codes.frame_length);
        codes
    }

    /// Writes codes as one group launched now: each shows on `F + delay`, `F` the frame being made.
    fn write_group(&mut self, codes: &Controls) {
        let delays = self.sensor.delays;
        let launched = self.frames.checked_sub(1);
        let from = |d: u8| launched.map_or(u64::from(d) - 1, |f| f + u64::from(d));
        self.write_lanes(codes, [from(delays[0]), from(delays[1]), from(delays[2])]);
    }

    /// Writes codes at once, with no group and no delay: in force from the next frame to begin.
    fn write_now(&mut self, codes: &Controls) {
        let next = self.frames;
        self.write_lanes(codes, [next; 3]);
    }

    fn write_lanes(&mut self, codes: &Controls, from: [u64; 3]) {
        let values = [codes.exposure, codes.analogue_gain, codes.frame_length];
        for ((lane, value), from) in self.lanes.iter_mut().zip(values).zip(from) {
            if let Some(code) = value {
                lane.write(from, code);
            }
        }
        self.writes += 1;
    }

    /// The receiver begins frame `k`: the codes in force on it, which are kept for read-back.
    pub fn begin_frame(&mut self, k: u64) -> Codes {
        let codes = Codes {
            exposure: self.lanes[0].at(k),
            analogue_gain: self.lanes[1].at(k),
            frame_length: self.lanes[2].at(k),
        };
        self.frames = self.frames.max(k + 1);
        self.kept.insert(k, codes);
        while self.kept.len() > KEEP_FRAMES {
            self.kept.pop_first();
        }
        codes
    }

    /// The frame period of the next frame to begin, in ns (at least 1).
    #[must_use]
    pub fn period_ns(&self) -> u64 {
        let Some(mode) = self.mode() else {
            return 1;
        };
        let lines = self.lanes[2].peek(self.frames);
        let ps = u128::from(mode.line_time_ps) * u128::from(lines);
        u64::try_from(ps / 1000).unwrap_or(u64::MAX).max(1)
    }

    /// The codes in force on frame `k`, if it is among the last [`KEEP_FRAMES`] made.
    #[must_use]
    pub fn frame(&self, k: u64) -> Option<Codes> {
        self.kept.get(&k).copied()
    }

    /// The last code written to each lane (exposure, analogue gain, frame length), landed or not.
    #[must_use]
    pub fn last_written(&self) -> [Option<u32>; 3] {
        [self.lanes[0].last, self.lanes[1].last, self.lanes[2].last]
    }

    /// How many writes the driver has made (a group or an immediate write is one).
    #[must_use]
    pub fn writes(&self) -> u64 {
        self.writes
    }
}

// ---------------------------------------------------------------- the driver

const KEYS: &[Key] = &[Key::required("camera", Kind::Str)];

/// Which way the receiver's count was read.
#[derive(Clone, Copy)]
enum Probe {
    Count(FrameStarts),
    Unknown,
    Unsupported,
}

/// What a post's landing was known as.
#[derive(Clone, Copy)]
enum Outcome {
    Known(Landing),
    Unknown,
    Unsupported,
}

/// The `synth-sensor` driver: `camera.sensor/1` over a [`SynthState`] on its chain, named by the
/// board's `camera` setting. It needs no hardware, only its link to the receiver whose frames it
/// counts.
#[driver("synth-sensor", provides = [CameraSensor])]
pub struct SynthDriver {
    #[link]
    receiver: Option<Dev<dyn CameraReceiver>>,
    home: Home,
    camera: String,
    /// The selected mode's codes as the driver holds them, and the last request's clamp bits.
    current: Option<(u16, Codes, u8)>,
    streaming: bool,
    flips: (bool, bool),
    held: HeldPosts,
    applied: Option<FrameValues>,
    last: Option<(FrameValues, Outcome)>,
}

impl Lifecycle for SynthDriver {
    type Needs = SynthDriverNeeds;
    const TICKS: bool = true;
    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)
    }
    fn start(needs: SynthDriverNeeds, cfg: &Config<'_>) -> Result<Self> {
        let home = Home::lookup(cfg.board());
        let camera = cfg
            .str("camera")
            .ok_or(Status::INVALID_ARGUMENT)?
            .to_string();
        // A camera the instance does not have is a board that names the wrong one.
        home.chain()
            .with_synth(&camera, |state| {
                state.selected = None;
                state.streaming = false;
            })
            .ok_or(Status::NOT_FOUND)?;
        Ok(Self {
            receiver: needs.receiver,
            home,
            camera,
            current: None,
            streaming: false,
            flips: (false, false),
            held: HeldPosts::new(),
            applied: None,
            last: None,
        })
    }
    fn health(&self) -> Health {
        let mut faults = self.home.chain().faults();
        match faults.sensor {
            Some(SensorFault::Failed(why)) => Health::Failed(why),
            Some(SensorFault::Gone(why)) => {
                faults.sensor = None;
                Health::Gone(why)
            }
            None => Health::Ok,
        }
    }
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        if !self.streaming || self.held.is_empty() {
            return None;
        }
        self.write_held();
        if self.held.is_empty() {
            return None;
        }
        let quarter = self.state(|s| s.period_ns()).unwrap_or(0) / 4;
        Some(now_ns.saturating_add(quarter.max(HELD_POLL_MIN_NS)))
    }
}

impl Drop for SynthDriver {
    fn drop(&mut self) {
        self.state(|s| s.streaming = false);
    }
}

impl SynthDriver {
    fn state<R>(&self, f: impl FnOnce(&mut SynthState) -> R) -> Option<R> {
        self.home.chain().with_synth(&self.camera, f)
    }

    /// `IO` while the sensor's fault says it fails.
    fn check_fault(&self) -> Result<()> {
        match self.home.chain().faults().sensor {
            Some(SensorFault::Failed(_)) => Err(Status::IO),
            _ => Ok(()),
        }
    }

    fn selected_mode(&self) -> Result<(SynthMode, [u8; 3], u16, Codes)> {
        let (index, codes, _) = self.current.ok_or(Status::FAILED_PRECONDITION)?;
        let (mode, delays) = self
            .state(|s| (s.mode(), s.sensor.delays))
            .ok_or(Status::NO_DEVICE)?;
        Ok((
            mode.ok_or(Status::FAILED_PRECONDITION)?,
            delays,
            index,
            codes,
        ))
    }

    /// `controls` over `codes`, clamped to the mode, and the clamp bits.
    fn merged(codes: Codes, controls: &Controls, mode: &SynthMode) -> Result<(Codes, u8)> {
        if controls.digital_gain.is_some() {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mut clamped = 0;
        let mut clamp = |v: u32, lo: u32, hi: u32, bit: u8| {
            let applied = v.clamp(lo, hi);
            if applied != v {
                clamped |= bit;
            }
            applied
        };
        let frame_length = clamp(
            controls.frame_length.unwrap_or(codes.frame_length),
            mode.frame_length_min(),
            FRAME_LENGTH_MAX,
            CLAMP_FRAME_LENGTH,
        );
        let analogue_gain = clamp(
            controls.analogue_gain.unwrap_or(codes.analogue_gain),
            GAIN_MIN,
            GAIN_MAX,
            CLAMP_ANALOGUE_GAIN,
        );
        let exposure = clamp(
            controls.exposure.unwrap_or(codes.exposure),
            EXPOSURE_MIN,
            SynthMode::exposure_max(frame_length),
            CLAMP_EXPOSURE,
        );
        Ok((
            Codes {
                exposure,
                analogue_gain,
                frame_length,
            },
            clamped,
        ))
    }

    /// The codes one request writes: each it named, at its applied value, and the exposure too when
    /// a shorter frame pulled it in.
    fn written(controls: &Controls, before: Codes, after: Codes) -> Controls {
        Controls {
            exposure: (controls.exposure.is_some() || after.exposure != before.exposure)
                .then_some(after.exposure),
            analogue_gain: controls.analogue_gain.map(|_| after.analogue_gain),
            digital_gain: None,
            frame_length: controls.frame_length.map(|_| after.frame_length),
        }
    }

    fn probe(&mut self) -> Probe {
        let Some(receiver) = self.receiver.as_mut() else {
            return Probe::Unsupported;
        };
        match receiver.frame_starts() {
            Ok(Some(count)) => Probe::Count(count),
            Ok(None) => Probe::Unknown,
            Err(Status::NOT_SUPPORTED) => Probe::Unsupported,
            Err(_) => Probe::Unknown,
        }
    }

    /// Writes `values` as one group and reads where it lands (the module's landing rule). With
    /// `must_know`, a post whose landing cannot be read is refused before anything is written.
    fn post(&mut self, values: FrameValues, must_know: bool) -> Result<Outcome> {
        let (mode, delays, index, codes) = self.selected_mode()?;
        self.check_fault()?;
        let (merged, clamped) = Self::merged(codes, &values.controls, &mode)?;
        let written = Self::written(&values.controls, codes, merged);
        let before = self.probe();
        if must_know {
            match before {
                Probe::Count(_) => {}
                Probe::Unknown => return Err(Status::BUSY),
                Probe::Unsupported => return Err(Status::NOT_SUPPORTED),
            }
        }
        self.state(|s| s.write_group(&written))
            .ok_or(Status::NO_DEVICE)?;
        self.current = Some((index, merged, clamped));
        self.applied = Some(values);
        let after = self.probe();
        let outcome = match (before, after) {
            (Probe::Count(b), Probe::Count(a)) => {
                Outcome::Known(landing_of(launch_frame(b, a), delays, &values.controls))
            }
            (Probe::Unsupported, _) | (_, Probe::Unsupported) => Outcome::Unsupported,
            _ => Outcome::Unknown,
        };
        self.last = Some((values, outcome));
        Ok(outcome)
    }

    /// Writes every held post whose write frame has begun, soonest first.
    fn write_held(&mut self) {
        let Probe::Count(starts) = self.probe() else {
            return;
        };
        let Some(current) = starts.count.checked_sub(1) else {
            return;
        };
        while self.streaming {
            let Some(post) = self.held.take_due(current) else {
                break;
            };
            let _ = self.post(post.values, false);
        }
    }

    fn streaming_or_refused(&self) -> Result<()> {
        if self.streaming {
            Ok(())
        } else {
            Err(Status::INVALID_ARGUMENT)
        }
    }

    fn known(outcome: Outcome) -> Result<Landing> {
        match outcome {
            Outcome::Known(landing) => Ok(landing),
            Outcome::Unknown => Err(Status::BUSY),
            Outcome::Unsupported => Err(Status::NOT_SUPPORTED),
        }
    }

    fn one(controls: Controls) -> FrameValues {
        FrameValues {
            identity: 0,
            controls,
        }
    }
}

impl CameraSensor for SynthDriver {
    fn info(&mut self) -> Result<SensorInfo> {
        let modes = self
            .state(|s| s.sensor.modes.clone())
            .ok_or(Status::NO_DEVICE)?;
        Ok(SensorInfo {
            modes: u16::try_from(modes.len()).unwrap_or(u16::MAX),
            array_width: modes.iter().map(|m| m.width).max().unwrap_or(0),
            array_height: modes.iter().map(|m| m.height).max().unwrap_or(0),
            test_patterns: TEST_PATTERNS,
            embedded_data: EmbeddedData::None,
        })
    }

    fn mode(&mut self, index: u16) -> Result<Mode> {
        self.state(|s| {
            s.sensor
                .modes
                .get(usize::from(index))
                .map(|m| m.describe(s.sensor.delays))
        })
        .ok_or(Status::NO_DEVICE)?
        .ok_or(Status::NOT_FOUND)
    }

    fn select_mode(&mut self, index: u16) -> Result<()> {
        if self.streaming {
            return Err(Status::BUSY);
        }
        let codes = self
            .state(|s| (usize::from(index) < s.sensor.modes.len()).then(|| s.select(index)))
            .ok_or(Status::NO_DEVICE)?
            .ok_or(Status::NOT_FOUND)?;
        self.current = Some((index, codes, 0));
        self.held.clear();
        Ok(())
    }

    fn selected(&mut self) -> Result<Option<u16>> {
        Ok(self.current.map(|(index, _, _)| index))
    }

    fn start(&mut self) -> Result<()> {
        if self.current.is_none() {
            return Err(Status::FAILED_PRECONDITION);
        }
        self.check_fault()?;
        self.held.clear();
        if self.streaming {
            return Ok(());
        }
        let now = self.home.chain().source_now();
        self.state(|s| {
            s.streaming = true;
            s.started_at = now;
            s.frames = 0;
        })
        .ok_or(Status::NO_DEVICE)?;
        self.streaming = true;
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.held.clear();
        self.streaming = false;
        self.state(|s| s.streaming = false);
        Ok(())
    }

    fn set_controls(&mut self, controls: Controls) -> Result<()> {
        let (mode, _, index, codes) = self.selected_mode()?;
        self.check_fault()?;
        let (merged, clamped) = Self::merged(codes, &controls, &mode)?;
        let written = Self::written(&controls, codes, merged);
        self.state(|s| s.write_now(&written))
            .ok_or(Status::NO_DEVICE)?;
        self.current = Some((index, merged, clamped));
        Ok(())
    }

    fn post_values(&mut self, values: FrameValues) -> Result<()> {
        self.selected_mode()?;
        self.streaming_or_refused()?;
        self.post(values, false).map(|_| ())
    }

    fn applied(&mut self) -> Result<Option<FrameValues>> {
        Ok(self.applied)
    }

    fn set_flips(&mut self, horizontal: bool, vertical: bool) -> Result<BayerOrder> {
        self.check_fault()?;
        self.flips = (horizontal, vertical);
        Ok(match (horizontal, vertical) {
            (false, false) => BayerOrder::Rggb,
            (true, false) => BayerOrder::Grbg,
            (false, true) => BayerOrder::Gbrg,
            (true, true) => BayerOrder::Bggr,
        })
    }

    fn set_test_pattern(&mut self, code: u16) -> Result<()> {
        if code > TEST_PATTERNS {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.check_fault()?;
        self.state(|s| s.test_pattern = code)
            .ok_or(Status::NO_DEVICE)
    }

    fn identity(&mut self, _into: &mut [u8]) -> Result<usize> {
        // No kernel names a synthetic sensor.
        Err(Status::NOT_SUPPORTED)
    }

    fn post_values_at(&mut self, values: FrameValues) -> Result<Landing> {
        self.selected_mode()?;
        self.streaming_or_refused()?;
        let outcome = self.post(values, true)?;
        Self::known(outcome)
    }

    fn applied_landing(&mut self) -> Result<Option<AppliedLanding>> {
        match self.last {
            None => Ok(None),
            Some((values, Outcome::Known(landing))) => Ok(Some(AppliedLanding { values, landing })),
            Some((_, Outcome::Unknown)) => Err(Status::BUSY),
            Some((_, Outcome::Unsupported)) => Err(Status::NOT_SUPPORTED),
        }
    }

    fn in_force(&mut self) -> Result<InForce> {
        Ok(match self.current {
            Some((_, codes, clamped)) => InForce {
                exposure_lines: Some(codes.exposure >> EXPOSURE_FRACTION_BITS),
                analogue_gain: Some(codes.analogue_gain),
                frame_length: Some(codes.frame_length),
                clamped,
            },
            None => InForce::default(),
        })
    }

    fn set_exposure(&mut self, lines: u32) -> Result<Landing> {
        let lines = lines.min(u32::MAX >> EXPOSURE_FRACTION_BITS);
        self.post_values_at(Self::one(Controls {
            exposure: Some(lines << EXPOSURE_FRACTION_BITS),
            ..Controls::default()
        }))
    }

    fn set_analogue_gain(&mut self, code: u32) -> Result<Landing> {
        self.post_values_at(Self::one(Controls {
            analogue_gain: Some(code),
            ..Controls::default()
        }))
    }

    fn set_frame_length(&mut self, lines: u32) -> Result<Landing> {
        self.post_values_at(Self::one(Controls {
            frame_length: Some(lines),
            ..Controls::default()
        }))
    }

    fn post_values_for(&mut self, frame: u64, values: FrameValues) -> Result<Landing> {
        let (mode, delays, _, codes) = self.selected_mode()?;
        self.check_fault()?;
        self.streaming_or_refused()?;
        Self::merged(codes, &values.controls, &mode)?;
        let write_in = write_frame(frame, delays, &values.controls)?;
        let in_progress = match self.probe() {
            Probe::Count(starts) => starts.count.checked_sub(1).ok_or(Status::BUSY)?,
            Probe::Unknown => return Err(Status::BUSY),
            Probe::Unsupported => return Err(Status::NOT_SUPPORTED),
        };
        if in_progress > write_in {
            return Err(Status::INVALID_ARGUMENT);
        }
        if in_progress == write_in {
            let outcome = self.post(values, true)?;
            return Self::known(outcome);
        }
        self.held.hold(HeldPost {
            frame,
            write_in,
            values,
        })?;
        Ok(landing_of(write_in, delays, &values.controls))
    }
}

/// Packs one row of 10-bit codes (a multiple of four of them) as RAW10 into `out`.
pub fn pack_row(values: &[u16], out: &mut [u8]) {
    crate::scene::pack_row(values, out);
}
