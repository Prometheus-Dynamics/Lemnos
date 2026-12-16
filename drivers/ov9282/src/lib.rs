//! The OV9282 monochrome global-shutter image sensor on I2C, served as `camera.sensor/1`.
//!
//! Status: **untested on hardware** (untested on board).
//!
//! Settings come from the device's `config` in the board file:
//!
//! - `address`: the 7-bit I2C address, default `0x60`.
//! - `continuous_clock`: the CSI-2 clock lane runs between lines as well, default false (the lane
//!   is gated, which needs a longer line).
//!
//! The driver only speaks to the sensor's registers. Power, the 24 MHz input clock, and the reset
//! line belong to the board. Binding reads the chip ID (`0x300a`, expected `0x9281`) once and
//! writes nothing: a sensor that does not acknowledge its address is absent, and one that answers
//! another ID is failed. Either refuses the bind, which the host retries under the failure rule.
//! Nothing is kept across a restart: each `start` writes the full configuration from reset
//! defaults upward.
//!
//! Power-up and software reset. The first `start` after creation does not touch the bus. It
//! answers at once in `PowerUp`, and the first chip-ID read happens on the first tick at least
//! [`POWER_UP_NS`] later. Every start, mode switch, resume, and recovery writes a software reset
//! (`0x0103 = 0x01`) from standby and waits [`SOFT_RESET_NS`] (5 ms) on ticks before programming
//! mode registers, so no stale analog or BLC state carries across mode switches or recoveries.
//!
//! Modes live in one table (`chip::MODES`): 1280x800, 1280x720, and 2x2-binned monochrome
//! 640x400, each at RAW10 and RAW8. Every mode reports `BayerOrder::Mono`.
//!
//! Exposure is in sixteenths of a line. `set_controls` writes directly with no group hold;
//! `post_values` writes inside a group hold (group 0 via `0x3208`, launched at the next vertical
//! blanking) so controls take effect together. Values are clamped to the selected mode's limits
//! before any write, and `in_force` reports the applied values and which controls were clamped.
//!
//! Timing. `post_values` writes exposure, gain, and frame length in one group, launched at the
//! next vertical blanking. All three controls report a delay of 2 frames in every mode.
//!
//! Landing frame. When linked to a counting receiver (`camera.receiver` `frame_starts`), every
//! post reads the frame-start count before and after the group's writes. `post_values_at` returns
//! each posted control's landing frame, and `applied_landing` reports the last post and landing.
//! `post_values_for` holds values for a future frame (up to `MAX_HELD_POSTS`) and writes them on
//! ticks in their write frame without allocating.
//!
//! Values from a ring. A board that attaches a `values` job stream (`job_bytes >= 64`) can push
//! encoded `FrameValues` jobs. The driver polls the ring every [`VALUES_POLL_NS`] while streaming
//! and applies the latest decodable job under group hold.
//!
//! Gain. Analogue gain codes are linear Q4.4 sixteenths (`0x10..=0xff`, unity `0x10`,
//! `GainLaw::Linear`). Digital gain is not exposed.
//!
//! Embedded data. None: `SensorInfo::embedded_data` is `EmbeddedData::None`.
//!
//! First-frame masking. The sensor masks one frame after streaming starts (`0x4242 = 1`), so
//! `Mode::drop_frames` is 0.
//!
//! OTP guard. Register `0x3d80` (`chip::OTP_PROGRAM`) is never written: `chip::write` is the only
//! register write path and refuses it with `Status::NOT_PERMITTED`.
//!
//! Failures and silence watch. A bus error while streaming, or a linked receiver whose frame-start
//! count stops advancing past [`silence_bound_ns`], starts recovery with exponential backoff from
//! 250 ms capped at 8 s. The driver never gives up and never turns the sensor off on its own.
//!
//! The driver carries no calibration, 3A, or tuning: those belong to the caller.

#![no_std]
#![forbid(unsafe_code)]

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

/// Test hook to simulate an on-demand (triggered) mode where silence watch does not fire.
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
    ANA_CORE_2, ANALOGUE_GAIN, BAYER, CHIP_ID, CHIP_ID_EXPECTED, COMMON, DEFAULT_ADDRESS,
    DEFAULT_EXPOSURE_LINES, EXPOSURE, EXPOSURE_FRACTION_BITS, EXPOSURE_MIN, FIRST_FRAMES_MASKED,
    FLIP_BIT, FORMAT1, FORMAT2, FRAME_LENGTH, FRAME_OFF_COUNT, GATED_CLOCK, GROUP_ACCESS,
    GROUP_HOLD_END, GROUP_HOLD_START, GROUP_LAUNCH, LINE_LENGTH, MIPI_CTRL00, MODE_SELECT, MODES,
    ModeEntry, PLL2_MULTIPLIER, SOFT_RESET, SOFT_RESET_CMD, STANDBY, STREAMING, TEST_PATTERN,
    TEST_PATTERNS,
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

/// No kernel driver binds this sensor; link identity is not confirmed from this side.
const IDENTITY: Option<&[u8]> = None;

/// Fixed health reason while recovering from a silent stream.
const SILENT_REASON: &str = "no frame start: restarting the sensor";

const START: MethodId = MethodId {
    contract: 0,
    method: 5,
};
const STOP: MethodId = MethodId {
    contract: 0,
    method: 6,
};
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

/// Delay between first `start` and first chip-ID read (covers power-rail, reset, and XVCLK settle).
pub const POWER_UP_NS: u64 = 10_000_000;
/// Settle time after software reset (`0x0103 = 0x01`) before the next register write.
pub const SOFT_RESET_NS: u64 = 5_000_000;
/// Initial recovery backoff delay.
const BACKOFF_FIRST_NS: u64 = 250_000_000;
/// Maximum recovery backoff delay (8 s cap per the failure rule).
const BACKOFF_MAX_NS: u64 = 8_000_000_000;

/// Poll interval for the optional `values` job ring while streaming.
pub const VALUES_POLL_NS: u64 = 1_000_000;
/// Watch interval for checking the linked receiver's frame-start count.
pub const RECEIVER_WATCH_NS: u64 = 100_000_000;

/// Floor for held-post polling so very high frame rates do not busy-loop.
pub const HELD_POLL_MIN_NS: u64 = 250_000;
/// Frame periods without a frame start before judging silence.
pub const SILENCE_FRAMES: u64 = 4;
/// Extra timing margin added to two watch intervals for the silence floor.
pub const SILENCE_MARGIN_NS: u64 = 50_000_000;
/// Floor of the silence bound: two watch intervals plus margin.
pub const SILENCE_MIN_NS: u64 = 2 * RECEIVER_WATCH_NS + SILENCE_MARGIN_NS;
/// Grace period added for the first frame after a restart.
pub const FIRST_FRAME_NS: u64 = 3_000_000_000;
/// Frames that must pass after a frame-length change before retiring the longer bound.
const SETTLE_FRAMES: u8 = 3;
/// Maximum jobs drained per poll (`lemnos-wire` `MAX_JOB_SLOTS`).
const MAX_JOBS_PER_POLL: usize = 64;
/// Stack buffer size for decoding one `FrameValues` job.
pub const JOB_BYTES: usize = 64;

/// Exponential backoff delay for recovery attempt `attempt`, capped at 8 s.
const fn backoff_ns(attempt: u32) -> u64 {
    let shifted = BACKOFF_FIRST_NS << if attempt > 5 { 5 } else { attempt };
    if shifted > BACKOFF_MAX_NS {
        BACKOFF_MAX_NS
    } else {
        shifted
    }
}

/// Reason the driver entered recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// A register write failed while streaming.
    Bus,
    /// The linked receiver's frame-start count stood still for this many milliseconds.
    Silent(u64),
}

/// State tracked by the receiver frame-start silence watch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Watch {
    due: u64,
    last: Option<u64>,
    before: Option<u64>,
    since: u64,
    advanced: bool,
    ever: bool,
    streak: u32,
    held_frame: u32,
    settled: u8,
}

impl Watch {
    /// Observes a known frame-start count; returns elapsed silence in ns (0 if it moved or is baseline).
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
            _ => {
                self.last = Some(count);
                self.since = now_ns;
                self.advanced = false;
                0
            }
        }
    }

    fn forget(&mut self) {
        self.last = None;
        self.advanced = false;
    }

    fn programmed(&mut self) {
        self.forget();
        self.held_frame = 0;
        self.settled = 0;
        self.due = 0;
    }
}

/// Silence bound in nanoseconds: `max(SILENCE_FRAMES * period_ps / 1000, SILENCE_MIN_NS)`.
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

/// Driver state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Stopped,
    PowerUp {
        due: Option<u64>,
    },
    Resetting {
        due: Option<u64>,
        recovery: Option<u32>,
    },
    Streaming,
    Recovering {
        attempt: u32,
        due: Option<u64>,
    },
}

/// Active control values in force for the selected mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Current {
    exposure: u32,
    analogue_gain: u32,
    frame_length: u32,
    clamped: u8,
}

impl Current {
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

    /// Merges `controls` over `self`, clamping to `mode`'s limits. Frame length is clamped first
    /// so exposure is always pulled within `frame_length - EXPOSURE_MARGIN`.
    fn merged(self, controls: &Controls, mode: &ModeEntry) -> Result<Self> {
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

fn clamp_to(value: u32, min: u32, max: u32, flag: u8, clamped: &mut u8) -> u32 {
    let applied = value.clamp(min, max);
    if applied != value {
        *clamped |= flag;
    }
    applied
}

/// Registers to write for one control request, including exposure when a shorter frame pulled it in.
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    Count(FrameStarts),
    Unknown,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Known(Landing),
    Unknown,
    Unsupported,
}

/// An OV9282 monochrome global-shutter sensor.
#[driver("ov9282", provides = [CameraSensor])]
pub struct Ov9282 {
    #[needs]
    bus: I2c,
    /// Optional job stream carrying encoded `FrameValues`.
    #[needs(optional, job)]
    values: Option<StreamHandle>,
    /// Optional linked receiver for landing-frame tracking and silence watching.
    #[link]
    _receiver: Option<Dev<dyn CameraReceiver>>,
    link_check: LinkCheck,
    address: u8,
    continuous_clock: bool,
    selected: Option<(u16, Current)>,
    state: State,
    cause: Cause,
    watch: Watch,
    flip_horizontal: bool,
    flip_vertical: bool,
    test_pattern: u16,
    applied: Option<FrameValues>,
    last: Option<(FrameValues, Outcome)>,
    held: HeldPosts,
    powered: bool,
    caller: Option<CallerId>,
    owner: Option<CallerId>,
}

const RESUME_VERSION: u8 = 1;
const RESUME_LEN: usize = 27;
const FLAG_SELECTED: u8 = 1 << 0;
const FLAG_STREAMING: u8 = 1 << 1;
const FLAG_FLIP_H: u8 = 1 << 2;
const FLAG_FLIP_V: u8 = 1 << 3;
const FLAG_OWNED: u8 = 1 << 4;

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

const KEYS: &[Key] = &[
    Key::optional("address", Kind::Int),
    Key::optional("continuous_clock", Kind::Bool),
];

impl Lifecycle for Ov9282 {
    type Needs = Ov9282Needs;
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;
    const TICKS: bool = true;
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
            let _ = CameraSensor::stop(self);
        }
    }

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

    fn start(needs: Ov9282Needs, cfg: &Config<'_>) -> Result<Self> {
        let mut needs = needs;
        let address = address_from_config(cfg)?;
        identify_at_bind(&mut needs.bus, address, cfg)?;
        let link_check = link_check(needs._receiver.as_mut())?;
        Ok(Self {
            bus: needs.bus,
            values: needs.values,
            _receiver: needs._receiver,
            link_check,
            address,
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
            owner: None,
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(Item::action("start", START));
        out.add(Item::action("stop", STOP));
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
            _ => Figures::NONE,
        }
    }

    fn health(&self) -> Health {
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
            (_, LinkCheck::Unknown(reason)) => Health::Degraded(reason),
            _ => Health::Ok,
        }
    }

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
                let read = self.read_starts();
                if matches!(read, Some(Err(Status::NO_DEVICE | Status::STALE_HANDLE))) {
                    self.lost_receiver();
                    return None;
                }
                if let Some(read) = read
                    && self.judge(now_ns, read)
                {
                    return self.tick(now_ns);
                }
                self.take_values();
                self.write_held();
                let poll = self
                    .values
                    .as_ref()
                    .map(|_| now_ns.saturating_add(VALUES_POLL_NS));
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

impl Ov9282 {
    fn with_values_poll(&self, now_ns: u64, next: Option<u64>) -> Option<u64> {
        if self.values.is_some() {
            let poll = now_ns.saturating_add(VALUES_POLL_NS);
            Some(next.map_or(poll, |at| at.min(poll)))
        } else {
            next
        }
    }

    fn streaming_tick(&self, now_ns: u64) -> Option<u64> {
        let poll = self
            .values
            .as_ref()
            .map(|_| now_ns.saturating_add(VALUES_POLL_NS));
        let watch = self
            ._receiver
            .as_ref()
            .map(|_| now_ns.saturating_add(RECEIVER_WATCH_NS));
        match (poll, watch) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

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

    fn take_values(&mut self) {
        let Some(values) = self.values.as_mut() else {
            return;
        };
        let mut buf = [0u8; JOB_BYTES];
        let mut latest = None;
        for _ in 0..MAX_JOBS_PER_POLL {
            match values.next_job(&mut buf) {
                Ok(Some(len)) => {
                    if let Some(decoded) = decode_job(&buf[..len]) {
                        latest = Some(decoded);
                    }
                }
                _ => break,
            }
        }
        if let Some(values) = latest {
            let _ = self.apply(values);
        }
    }

    fn discard_values(&mut self) {
        let Some(values) = self.values.as_mut() else {
            return;
        };
        let mut buf = [0u8; JOB_BYTES];
        for _ in 0..MAX_JOBS_PER_POLL {
            if !matches!(values.next_job(&mut buf), Ok(Some(_))) {
                break;
            }
        }
    }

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

    fn held_poll_ns(&self) -> u64 {
        let Ok((entry, current)) = self.mode_entry() else {
            return HELD_POLL_MIN_NS;
        };
        let period_ps = entry
            .describe(self.continuous_clock)
            .period_ps(current.frame_length);
        let quarter_ns = if period_ps <= u64::MAX as u128 {
            (period_ps as u64) / 4000
        } else {
            u64::try_from(period_ps / 4000).unwrap_or(u64::MAX)
        };
        quarter_ns.max(HELD_POLL_MIN_NS)
    }

    fn apply(&mut self, values: FrameValues) -> Result<()> {
        self.post(values, false).map(|_| ())
    }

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

    fn reg(&mut self, register: u16, value: u8) -> Result<()> {
        chip::write(&mut self.bus, self.address, register, value)
    }

    fn multi(&mut self, register: u16, value: u32, count: u16) -> Result<()> {
        for offset in 0..count {
            let shift = 8 * u32::from(count - 1 - offset);
            self.reg(register + offset, (value >> shift) as u8)?;
        }
        Ok(())
    }

    fn mode_entry(&self) -> Result<(&'static ModeEntry, Current)> {
        let (index, current) = self.selected.ok_or(Status::FAILED_PRECONDITION)?;
        Ok((&MODES[usize::from(index)], current))
    }

    fn keep(&mut self, current: Current) {
        if let Some((_, slot)) = &mut self.selected {
            if slot.frame_length != current.frame_length {
                self.watch.held_frame = self.watch.held_frame.max(slot.frame_length);
                self.watch.settled = 0;
            }
            *slot = current;
        }
    }

    fn read_starts(&mut self) -> Option<Result<Option<FrameStarts>>> {
        self._receiver
            .as_mut()
            .map(|receiver| receiver.frame_starts())
    }

    fn receiver_lost(&mut self) -> bool {
        matches!(
            self.read_starts(),
            Some(Err(Status::NO_DEVICE | Status::STALE_HANDLE))
        )
    }

    fn silence_bound(&self) -> Option<u64> {
        let (entry, current) = self.mode_entry().ok()?;
        let mode = entry.describe(self.continuous_clock);
        let frame_length = current.frame_length.max(self.watch.held_frame);
        Some(silence_bound_ns(mode.period_ps(frame_length)))
    }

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

    fn lost_receiver(&mut self) {
        let _ = self.reg(MODE_SELECT, STANDBY);
        self.state = State::Stopped;
        self.watch = Watch::default();
        self.held.clear();
    }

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

    /// Writes `controls` under Group 0 hold (`0x3208`) and launches at next vertical blanking.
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

    fn format_regs(&self, entry: &ModeEntry) -> (u8, u8) {
        let bit = |on: bool| if on { FLIP_BIT } else { 0 };
        (
            entry.window.format1 | bit(self.flip_vertical),
            entry.window.format2 | bit(self.flip_horizontal),
        )
    }

    fn issue_reset(&mut self) -> Result<()> {
        let _ = self.mode_entry()?;
        let id = chip::read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if id != CHIP_ID_EXPECTED {
            return Err(Status::NO_DEVICE);
        }
        self.powered = true;
        self.reg(MODE_SELECT, STANDBY)?;
        self.reg(SOFT_RESET, SOFT_RESET_CMD)
    }

    fn program(&mut self) -> Result<()> {
        let (entry, current) = self.mode_entry()?;
        let id = chip::read_u16(&mut self.bus, self.address, CHIP_ID)?;
        if id != CHIP_ID_EXPECTED {
            return Err(Status::NO_DEVICE);
        }
        self.powered = true;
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

impl CameraSensor for Ov9282 {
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
            self.owner = self.caller;
            self.watch = Watch::default();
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
            self.state = State::PowerUp { due: None };
            return Ok(());
        }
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
            self.state = State::Stopped;
            return Ok(());
        }
        if matches!(self.state, State::Resetting { .. }) {
            self.state = State::Stopped;
            self.watch = Watch::default();
            return Ok(());
        }
        self.reg(MODE_SELECT, STANDBY)?;
        self.state = State::Stopped;
        self.watch = Watch::default();
        Ok(())
    }

    fn set_controls(&mut self, controls: Controls) -> Result<()> {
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
        self.mode_entry()?;
        self.check_not_recovering()?;
        if self.state != State::Streaming {
            return Err(Status::INVALID_ARGUMENT);
        }
        self.apply(values)
    }

    fn post_values_at(&mut self, values: FrameValues) -> Result<Landing> {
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

    fn set_exposure(&mut self, lines: u32) -> Result<Landing> {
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
        let (entry, current) = self.mode_entry()?;
        self.check_not_recovering()?;
        if self.state != State::Streaming {
            return Err(Status::INVALID_ARGUMENT);
        }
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

    fn identity(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = IDENTITY.ok_or(Status::NOT_SUPPORTED)?;
        into.get_mut(..name.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?
            .copy_from_slice(name);
        Ok(name.len())
    }
}

fn pattern_value(code: u16) -> u8 {
    match code {
        0 => 0,
        code => TEST_PATTERNS
            .get(usize::from(code) - 1)
            .copied()
            .unwrap_or(0),
    }
}

fn decode_job(job: &[u8]) -> Option<FrameValues> {
    let mut from = Reader::new(job);
    let values = FrameValues::decode(&mut from).ok()?;
    (from.remaining() == 0).then_some(values)
}

fn identify_at_bind(bus: &mut I2c, address: u8, cfg: &Config<'_>) -> Result<()> {
    match chip::read_id(bus, address) {
        Ok(CHIP_ID_EXPECTED) => Ok(()),
        Ok(found) => Err(cfg.refuse(
            Status::NOT_SUPPORTED,
            RefusalKind::Failed,
            format_args!(
                "the sensor at {address:#04x} answers ID {found:#06x}, expected {CHIP_ID_EXPECTED:#06x}"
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

fn continuous_clock_from_config(cfg: &Config<'_>) -> Result<bool> {
    match cfg.get("continuous_clock") {
        None => Ok(false),
        Some(ConfigValue::Bool(on)) => Ok(on),
        Some(_) => Err(Status::INVALID_ARGUMENT),
    }
}
