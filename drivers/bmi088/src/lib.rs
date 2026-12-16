//! The BMI088 accelerometer and gyroscope, served as `accelerometer/1` (m/s²)
//! and `gyroscope/1` (rad/s), over I2C, with the die temperature as
//! `temperature/1` (°C).
//!
//! The chip is two dies on one bus at two addresses. Each contract reads its
//! own die, so the two are independent: a missing gyroscope leaves the
//! accelerometer working. The temperature sensor is on the accelerometer die:
//! one 2-byte transfer, updated by the chip every 1.28 s. Health is the device's, and names the first die that
//! is not working. A die nobody has read yet is not working.
//!
//! Settings come from the device's `config` in the board file:
//!
//! - `accel_address` (default `0x18`) and `gyro_address` (default `0x68`): the
//!   7-bit addresses.
//! - `accel_range` (g: 3, 6, 12 or 24; default 6) and `accel_rate` (Hz: 12.5,
//!   25, 50, 100, 200, 400, 800 or 1600; default 100).
//! - `gyro_range` (degrees per second: 125, 250, 500, 1000 or 2000; default
//!   2000) and `gyro_rate` (Hz: 100, 200, 400, 1000 or 2000; default 2000).
//! - `fifo` (bool; default false): read through the chip's FIFOs. See below.
//! - `mount_roll_deg`, `mount_pitch_deg`, `mount_yaw_deg` (degrees, each a whole number of
//!   quarter turns; default 0): how the chip sits on the board, the ZYX rotation from the chip's
//!   axes to the board's (`Rz(yaw) Ry(pitch) Rx(roll)`, the orientation driver's convention). Every
//!   sample, a read's and a batch's, is given in the board's axes. The mount comes before the
//!   unit's calibration, so a calibration is in the board's axes, as a capture through this
//!   driver sees them, and `raw_of` gives the reading before calibration in the board's axes. The board's frame is the board file's to say: z up and x forward as
//!   it is mounted. A quarter turn is exact: each board axis is one chip axis, its sign perhaps
//!   changed. Any other angle is refused.
//!
//! Power-up is timed work, and the driver never sleeps. The host ticks a device
//! from its bind, so each die's power-up runs without any client: the first
//! tick soft-resets the die, and later ticks check the chip ID, power the
//! accelerometer on and write its range and rate, one step at a time. Each step
//! is due when the chip's own wait since the step before has passed (the
//! datasheets' times: 1 ms after an accelerometer reset, 30 ms after a
//! gyroscope's, 1 ms between the accelerometer's suspend-mode writes, 5 ms after
//! it powers on), and the tick returns that time. Until a die is ready, a read
//! says `AGAIN` and steps nothing. The range and rate are read back, so a write
//! that landed too early fails its readback and the step is retried. A failed
//! step is retried by the tick from 100 ms, doubling, capped at 8 s; a wrong chip
//! ID is refused and nothing is written. A die that was ready and fails a
//! transfer starts over at the next tick. The driver never gives up and never
//! switches itself off.
//!
//! A read takes the die's current sample from its data registers: one transfer, with `fifo` on or
//! off. Without `fifo` there are no batches (`read_batch` is `NOT_SUPPORTED`).
//!
//! With `fifo`, the driver drains each die's FIFO into a fixed ring of its
//! last samples, and stamps them from the host's clock:
//!
//! - `tick` drains each die once its drain is due, one die a tick: with both due, the gyroscope's
//!   drain is the next tick's, due at once, so a read queued behind a drain waits for one. The
//!   period is half the
//!   FIFO's depth at the configured rate (73 accelerometer frames: 365 ms at 200 Hz, 91 ms at
//!   800 Hz; 50 gyroscope frames: 50 ms at 1000 Hz, 25 ms at 2000 Hz), so the FIFO cannot fill
//!   while nobody calls.
//! - `read` leaves the FIFO alone, so a reader polling for the newest value (a fusion at 100 Hz)
//!   costs one transfer a read, as without the FIFO, and every sample still reaches the batches.
//! - `read_batch` drains, then returns every sample the ring holds that the
//!   caller has not had, oldest first, as stamped records (see the contract
//!   crates). A batch that does not fit the caller's buffer keeps the rest for
//!   the next call. The ring holds one FIFO's worth (146 accelerometer and 100 gyroscope samples:
//!   182 ms at 800 Hz, 100 ms at 1000 Hz, 50 ms at 2000 Hz), so a batch reader must come back
//!   within that or lose samples, which health reports (`batch missed samples`).
//!
//! The FIFO is read in bursts of 32 frames, one transfer each: on the PIO bus a transfer costs a
//! wake-up, so the count matters more than the bytes. On the simulated chip, with a batch read
//! after every drain (`clock_tests.rs`, `at_*_hz_*`), the drains cost: the accelerometer at 800 Hz
//! about 77 transfers a second and 14 % of a 400 kHz bus; the gyroscope at 1000 Hz 80 and 14 %, at
//! 2000 Hz 160 and 29 %. Reads come on top, one transfer of 9 bytes each.
//!
//! Stamps. Every sample is stamped when the drain that takes it runs, so no batch waits for a clock.
//! A tick's drain stamps its samples from the die's sample clock once that has converged. Until then,
//! and for a drain whose brackets are too wide to use, it stamps them from the tick's time: the tick's
//! host time, less the sample periods back from the newest sample, flagged as tick time (see Mode).
//! The two clocks, and the reads they take:
//!
//! - The accelerometer reads its sensor time just before the FIFO's length and again just after it.
//!   The second read is bracketed by two host clock readings, and the FIFO's data is read only after
//!   both (`sensor_clock.rs`). The two reads bound the phase of the sample grid from both sides, and
//!   the next drain is aimed at the middle of the bounds. A least-squares line from sensor ticks to
//!   host time, through the second reads, maps a sample to host time, and it forgets old reads with
//!   exponential weights (O(1) state). The model publishes at the first drain at which two things
//!   hold: 16 host-timed batches have been taken (a drain whose bracket is too wide is not one), and
//!   the phase's bounds are within 1 ms. With every bracket taken that is the 16th drain, about 6 s
//!   at 200 Hz; each drain without a host time adds one drain period (365 ms) to it. The bounds
//!   close to the time between the drain's two sensor time reads (two transfers: about 0.3 ms at
//!   400 kHz), so on a bus where that is over 1 ms the model does not publish and the stamps stay
//!   tick time. The drain is due early by the lead its last host-timed drain measured, so that the
//!   FIFO's length read, which is what splits the bounds, falls at their middle (see `Die::tick`).
//! - The gyroscope has no sensor time, so its clock is its own FIFO's fill, read between two host
//!   clock readings (`gyro_clock.rs`). The count is exact, and the phase is bounded by the two
//!   readings, as the accelerometer's is. The model converges after 64 reads (about 16 s at 200 Hz)
//!   with the phase's window within 1 ms.
//!
//! Wide brackets. A bracket wider than 1 ms (`MAX_BRACKET_NS`, the phase's own budget: a wider reading
//! could move the phase by more than that) gives its drain no host time. The model is given nothing
//! from that drain, and its samples are stamped from the tick, flagged. A bracket that is narrow and
//! wrong (both readings off by the same amount) cannot be seen, and the model's phase takes that error.
//!
//! Re-anchor. A chip reset, a sensor time that jumps, a FIFO overflow or a failed transfer restarts the
//! model. Its samples are tick-stamped until it has converged again, and health names the restart (a
//! chip reset or a jump by name, an overflow with its loss). A restart is never a withholding.
//!
//! Monotone. A record's time is never earlier than the last record a batch wrote: a switch between
//! tick time and the model holds the stamp rather than moving it back. On the simulated chip the
//! tick-time stamps were within 8.3 ms of the true time on the board-shaped run (9 ms tick outliers),
//! and the model's within 0.13 ms (accelerometer) and 0.31 ms (gyroscope) on the same runs at
//! 200 Hz; at 800 Hz (accelerometer) 0.09 ms, and at 1000 and 2000 Hz (gyroscope) 0.15 and 0.11 ms.
//! Untested on board at those rates.
//!
//! Mode. `at_ns` is always a plain time: no flag bits. A reader that uses only `at_ns` gets monotonic,
//! plausible times in every mode. The mode of each record is carried beside it, by
//! `read_batch_stamped` (method 3 of each contract, an addition): one byte before each record, 1 for
//! tick time and 0 for the model. `read_batch` takes the same samples with the same bytes as before the
//! addition, so a consumer built before it is unchanged. Health does not name tick time: a die in tick
//! time with nothing else wrong is `Ok`, and the mode byte is where a reader sees it. Health names a
//! re-anchor (see Re-anchor) for one call.
//!
//! Measured on the same chip. Under 9 ms of error on both readings of a bracket, equal on each reading
//! (which no bracket shows), the gyroscope's stamps were 14.9 ms off and 24.6 ms apart at worst over
//! 12 runs of 45 s. With the two readings off independently, so that the brackets are visibly wide,
//! the worst was 4.8 ms and the largest gap 6.0 ms: no worse than tick time (4.8 ms and 9.7 ms).
//!
//! A read's drain has no tick, so it has no time of its own: its samples take the model's stamp once it
//! has converged, or wait for the next tick, which stamps them from tick time.
//!
//! A loss (a FIFO overflow, or a batch that the ring overwrote before it was
//! read) is reported in health from the call that found it, and until the read
//! after that call has ended. A FIFO overflow found by a tick is therefore
//! reported to the next read. The loss messages are `FIFO overflowed, samples
//! lost` and `batch missed samples`.
//!
//! Not in this driver: the alignment of the gyroscope to the accelerometer,
//! which the two clocks make possible but which is not built here (board check
//! 7 in `testing/board-runs/B8.md`), and the auto-calibration, which the caller
//! does (the chip does not calibrate itself).
//!
//! Retries of a failed die are its own ticks, under the backoff above. Reads never
//! step a die: a read that comes before the die is ready returns `AGAIN`.

#![no_std]

pub mod chip;
pub use chip::{AccelRange, AccelRate, Bmi088I2c, FixedSample, GyroRange, GyroRate, ImuConfig};
#[cfg(test)]
mod clock_tests;
mod gyro_clock;
mod mount;
mod sensor_clock;
#[cfg(test)]
mod tests;

use chip::{Failure, Frame, Kind, Setting};
use gyro_clock::GyroClock;
use lemnos_axis_cal::{Correction, Sensor};
use lemnos_contract_accelerometer::{Accelerometer, Sample as AccelSample};
use lemnos_contract_gyroscope::{Gyroscope, Sample as GyroSample};
use lemnos_contract_temperature::Temperature;
use lemnos_core::{
    Config, ConfigError, ConfigValue, Description, Encode, Health, HostClock, HostClockHandle, I2c,
    Item, Key, Lifecycle, MethodId, RefusalKind, Result, Status, Unit, Vector3, Writer, driver,
    status_of,
};
use mount::Mount;
use sensor_clock::{Event, MAX_BRACKET_NS, SensorClock};

/// The accelerometer's 7-bit address with SDO1 low.
pub const DEFAULT_ACCEL_ADDRESS: u8 = 0x18;
/// The gyroscope's 7-bit address with SDO2 low.
pub const DEFAULT_GYRO_ADDRESS: u8 = 0x68;

/// Every setting the driver reads from the board file. Each has a default, so none is required.
const KEYS: &[Key] = &[
    Key::optional("accel_address", lemnos_core::Kind::Int),
    Key::optional("accel_range", lemnos_core::Kind::Int),
    Key::optional("accel_rate", lemnos_core::Kind::Float),
    Key::optional("gyro_address", lemnos_core::Kind::Int),
    Key::optional("gyro_range", lemnos_core::Kind::Int),
    Key::optional("gyro_rate", lemnos_core::Kind::Int),
    Key::optional("fifo", lemnos_core::Kind::Bool),
    Key::optional("mount_roll_deg", lemnos_core::Kind::Float),
    Key::optional("mount_pitch_deg", lemnos_core::Kind::Float),
    Key::optional("mount_yaw_deg", lemnos_core::Kind::Float),
    Key::optional("accel_cal_offset_x", lemnos_core::Kind::Float),
    Key::optional("accel_cal_offset_y", lemnos_core::Kind::Float),
    Key::optional("accel_cal_offset_z", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_xx", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_xy", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_xz", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_yx", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_yy", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_yz", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_zx", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_zy", lemnos_core::Kind::Float),
    Key::optional("accel_cal_matrix_zz", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_offset_x", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_offset_y", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_offset_z", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_xx", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_xy", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_xz", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_yx", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_yy", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_yz", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_zx", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_zy", lemnos_core::Kind::Float),
    Key::optional("gyro_cal_matrix_zz", lemnos_core::Kind::Float),
];

/// How the chip sits on the board, from `mount_*_deg`: `None` unless each is a whole number of
/// quarter turns.
fn mount(cfg: &Config<'_>) -> Option<Mount> {
    let angle = |key| cfg.float(key).unwrap_or(0.0);
    Mount::from_degrees(
        angle("mount_roll_deg"),
        angle("mount_pitch_deg"),
        angle("mount_yaw_deg"),
    )
}

/// The unit's calibration of `sensor` from its settings (`lemnos-axis-cal`): `None` when it has none.
fn calibration<'a>(
    cfg: &Config<'a>,
    sensor: Sensor,
) -> core::result::Result<Option<Correction>, ConfigError<'a>> {
    Correction::from_settings(sensor, |key| cfg.float(key))
        .map_err(|e| ConfigError::new(e.key(), e.words()))
}

/// Bytes of one batch record (see the contract crates).
const RECORD_LEN: usize = 4 + 8 + (4 + 3 * 4);
/// Bytes of one stamped batch record: the mode, then a batch record (`read_batch_stamped`).
const STAMPED_LEN: usize = 1 + RECORD_LEN;
/// Ring slots: each die's FIFO depth in frames.
const ACC_RING: usize = chip::ACC_FIFO_FRAMES;
const GYRO_RING: usize = chip::GYRO_FIFO_FRAMES;
/// The waits the chips need between power-up steps, in ns: the dev line's `init` waits, from the
/// datasheets (`lemnos-drivers-bmi088`, `ACC_RESET_US` and the others). The gyroscope's
/// configure step waits 5 ms too, which is more than it needs: conservative, not measured.
const ACC_RESET_NS: u64 = 1_000_000;
const GYR_RESET_NS: u64 = 30_000_000;
const ACC_SUSPEND_NS: u64 = 1_000_000;
const ACC_POWER_NS: u64 = 5_000_000;
/// A failed power-up step is retried after this, doubling each time, capped at 8 s.
const RETRY_FIRST_NS: u64 = 100_000_000;
const RETRY_CAP_NS: u64 = 8_000_000_000;

const ACCEL_READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};
const GYRO_READ: MethodId = MethodId {
    contract: 1,
    method: 1,
};
const TEMP_READ: MethodId = MethodId {
    contract: 2,
    method: 1,
};

/// Where a die is in its power-up sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Not started, or its last failure sent it back here.
    Off,
    /// Soft-reset; the next step checks the chip ID again.
    Reset,
    /// Accelerometer only: suspend mode is off; the next step powers it on.
    Power,
    /// The next step writes the range and rate (and the FIFO setup).
    Configure,
    /// Measuring.
    Ready,
}

/// What a die is doing, as a health reason.
#[derive(Debug, Clone, Copy)]
enum Note {
    NotStarted,
    /// Reset, waiting for the chip to restart.
    Resetting,
    /// Accelerometer only: powered on in suspend mode, waiting for the chip to start.
    PoweringOn,
    /// Waiting for the range and rate to be written.
    Configuring,
    WrongId,
    Transfer,
    /// The FIFO overflowed: samples were lost inside the chip.
    Overflow,
    /// The ring overwrote samples before a batch took them.
    Batch,
    /// The sensor time went back: the sample clock was re-anchored.
    Reset,
    /// The sensor time jumped by more than the host clock agrees with: the sample clock was
    /// re-anchored.
    Jump,
}

fn text(kind: Kind, note: Note) -> &'static str {
    match (kind, note) {
        (Kind::Accel, Note::NotStarted) => "accelerometer: waiting for its first power-up step",
        (Kind::Accel, Note::Resetting) => "accelerometer: waiting for the chip to reset",
        (Kind::Accel, Note::PoweringOn) => "accelerometer: waiting for the chip to power on",
        (Kind::Accel, Note::Configuring) => {
            "accelerometer: waiting for its range and rate to be written"
        }
        (Kind::Accel, Note::WrongId) => "accelerometer: wrong chip id, retrying",
        (Kind::Accel, Note::Transfer) => "accelerometer: transfer failed, retrying",
        (Kind::Accel, Note::Overflow) => "accelerometer: FIFO overflowed, samples lost",
        (Kind::Accel, Note::Batch) => "accelerometer: batch missed samples",
        (Kind::Accel, Note::Reset) => {
            "accelerometer: its sensor time went back; its sample clock was re-anchored"
        }
        (Kind::Accel, Note::Jump) => {
            "accelerometer: its sensor time jumped; its sample clock was re-anchored"
        }
        (Kind::Gyro, Note::NotStarted) => "gyroscope: waiting for its first power-up step",
        (Kind::Gyro, Note::Resetting) => "gyroscope: waiting for the chip to reset",
        (Kind::Gyro, Note::PoweringOn) => "gyroscope: waiting for the chip to power on",
        (Kind::Gyro, Note::Configuring) => {
            "gyroscope: waiting for its range and rate to be written"
        }
        (Kind::Gyro, Note::WrongId) => "gyroscope: wrong chip id, retrying",
        (Kind::Gyro, Note::Transfer) => "gyroscope: transfer failed, retrying",
        (Kind::Gyro, Note::Overflow) => {
            "gyroscope: FIFO overflowed, samples lost; its sample clock was re-anchored"
        }
        (Kind::Gyro, Note::Batch) => "gyroscope: batch missed samples",
        (Kind::Gyro, Note::Reset) => "gyroscope: its clock went back",
        (Kind::Gyro, Note::Jump) => "gyroscope: its clock jumped",
    }
}

/// One sample in the ring. `seq` is its number, `u64::MAX` when the slot holds
/// no sample.
#[derive(Debug, Clone, Copy)]
struct Entry {
    seq: u64,
    at_ns: u64,
    raw: [i16; 3],
    /// Stamped: a batch may take it. An unstamped sample holds the batch until it is stamped.
    ready: bool,
    /// Stamped from the tick's time, not the sample clock's model (a stamped batch's mode for the record).
    tick: bool,
}

const EMPTY: Entry = Entry {
    seq: u64::MAX,
    at_ns: 0,
    raw: [0; 3],
    ready: false,
    tick: false,
};

/// One die: its address, settings, power-up phase, FIFO ring and newest sample.
struct Die<const RING: usize> {
    kind: Kind,
    address: u8,
    fifo: bool,
    setting: Setting,
    phase: Phase,
    /// The unit's calibration, which every reading and batch record goes through.
    calibration: Option<Correction>,
    /// The chip's axes to the board's, applied before the calibration.
    mount: Mount,
    note: &'static str,
    /// Samples the FIFO has produced so far, the ones it dropped included. The
    /// newest is `seq - 1`.
    seq: u64,
    ring: [Entry; RING],
    /// The next sample a batch takes.
    batch_next: u64,
    /// The last stamp a batch wrote: no later record is earlier (the switch between tick time and
    /// the model may move a stamp back, and this holds it).
    delivered: u64,
    /// The accelerometer's sample clock.
    clock: SensorClock,
    /// The gyroscope's sample clock, from its FIFO's fill.
    gyro_clock: GyroClock,
    /// The next sample to stamp. Samples before it are stamped, or dropped unstamped.
    stamped: u64,
    /// When the next tick drain is due, host ns (`None`: not draining).
    due: Option<u64>,
    /// The accelerometer's last extra wait before a drain, in 2^-32 of a sample period (see
    /// `spread`).
    spread: u32,
    /// The gyroscope's offset of its last drain, in ns, which the next drain takes back (see `tick`).
    spread_applied: u64,
    /// The accelerometer's lead: how long after a tick's time its drain read the FIFO's length, ns,
    /// as the last host-timed drain measured it (see `tick`). Zero until one has.
    lead_ns: u64,
    /// A loss a drain or batch found, not yet shown to a read.
    pending: Option<Note>,
    /// The loss a read shows in health.
    shown: Option<Note>,
    /// The next power-up step (or retry) is due, host ns. `None`: now.
    up_due: Option<u64>,
    /// The current retry wait after a failed step, ns. Zero when the last step worked.
    retry_ns: u64,
    /// A transfer failed and the die has not been ready since: a read reports the failure, so the
    /// host counts it, and not `AGAIN` (which is only the wait for a first start).
    failed: bool,
}

impl<const RING: usize> Die<RING> {
    #[inline(always)]
    /// A sample in SI units, through the unit's calibration.
    fn reading(&self, raw: [i16; 3]) -> Vector3 {
        let v = chip::to_vector(raw, self.setting.scale);
        let board = self.mount.apply([v.x, v.y, v.z]);
        let [x, y, z] = lemnos_axis_cal::apply(self.calibration.as_ref(), board);
        Vector3 { x, y, z }
    }

    fn new(kind: Kind, address: u8, fifo: bool, setting: Setting) -> Self {
        Self {
            kind,
            address,
            fifo,
            setting,
            phase: Phase::Off,
            calibration: None,
            mount: Mount::IDENTITY,
            note: text(kind, Note::NotStarted),
            seq: 0,
            ring: [EMPTY; RING],
            batch_next: 0,
            delivered: 0,
            clock: SensorClock::new(setting.period_ns),
            gyro_clock: GyroClock::default(),
            stamped: 0,
            due: None,
            spread: 0,
            spread_applied: 0,
            lead_ns: 0,
            pending: None,
            shown: None,
            up_due: None,
            retry_ns: 0,
            failed: false,
        }
    }

    /// What a read says while the die is not ready: the failure, when one happened, else `AGAIN`.
    fn not_ready(&self) -> Status {
        if self.failed {
            Status::IO
        } else {
            Status::AGAIN
        }
    }

    fn set(&mut self, phase: Phase) {
        self.phase = phase;
        let note = match phase {
            Phase::Off => Note::NotStarted,
            Phase::Reset => Note::Resetting,
            Phase::Power => Note::PoweringOn,
            Phase::Configure => Note::Configuring,
            Phase::Ready => return,
        };
        self.note = text(self.kind, note);
    }

    /// How long the chip needs after the step that brought it to its current phase.
    fn gap(&self) -> u64 {
        match (self.phase, self.kind) {
            (Phase::Reset, Kind::Accel) => ACC_RESET_NS,
            (Phase::Reset, Kind::Gyro) => GYR_RESET_NS,
            (Phase::Power, _) => ACC_SUSPEND_NS,
            (Phase::Configure, _) => ACC_POWER_NS,
            _ => 0,
        }
    }

    /// One power-up step, once its time has come. Returns when the next step, or the retry of
    /// this one, is due.
    fn step_up(&mut self, now: u64, bus: &mut I2c, clock: &dyn HostClock) -> Option<u64> {
        if let Some(due) = self.up_due
            && now < due
        {
            return Some(due);
        }
        self.up_due = None;
        match self.power(bus) {
            Ok(true) => {
                self.retry_ns = 0;
                self.failed = false;
                self.tick(now, bus, clock)
            }
            Ok(false) => {
                self.retry_ns = 0;
                let due = now.saturating_add(self.gap());
                self.up_due = Some(due);
                Some(due)
            }
            Err(failure) => {
                self.fail(&failure);
                self.retry_at(now)
            }
        }
    }

    /// Schedules the next attempt after a failure: from 100 ms, doubling, capped at 8 s.
    fn retry_at(&mut self, now: u64) -> Option<u64> {
        self.retry_ns = if self.retry_ns == 0 {
            RETRY_FIRST_NS
        } else {
            self.retry_ns.saturating_mul(2).min(RETRY_CAP_NS)
        };
        let due = now.saturating_add(self.retry_ns);
        self.up_due = Some(due);
        Some(due)
    }

    /// One step of power-up. `Ok(true)` once the die is ready to measure.
    fn power(&mut self, bus: &mut I2c) -> chip::Step<bool> {
        let (address, kind) = (self.address, self.kind);
        match self.phase {
            Phase::Off => {
                chip::check_id(bus, address, kind)?;
                chip::soft_reset(bus, address, kind);
                self.set(Phase::Reset);
                return Ok(false);
            }
            Phase::Reset => {
                chip::check_id(bus, address, kind)?;
                match kind {
                    Kind::Accel => {
                        chip::accel_power_config(bus, address)?;
                        self.set(Phase::Power);
                    }
                    Kind::Gyro => self.set(Phase::Configure),
                }
                return Ok(false);
            }
            Phase::Power => {
                chip::accel_power_control(bus, address)?;
                self.set(Phase::Configure);
                return Ok(false);
            }
            Phase::Configure => {
                chip::configure(bus, address, kind, self.setting, self.fifo)?;
                self.phase = Phase::Ready;
            }
            Phase::Ready => {}
        }
        Ok(true)
    }

    /// A read's sample: the die's newest one. `None` while the die is still powering up, which a
    /// read does not step (the tick does).
    fn sample(&mut self, bus: &mut I2c) -> chip::Step<Option<[i16; 3]>> {
        if self.phase != Phase::Ready {
            return Ok(None);
        }
        // The data registers hold the newest sample with the FIFO on or off: one transfer, and the
        // FIFO is left to the drains, which take every sample once.
        chip::read_axes(bus, self.address, self.kind).map(Some)
    }

    /// Drains the FIFO into the ring, stamps what it took, and records any loss. A tick's drain
    /// (`clock` and `now` given) reads the die's count between two host clock readings. A read's
    /// drain has neither, and its samples wait for a tick or the model.
    fn drain(
        &mut self,
        bus: &mut I2c,
        clock: Option<&dyn HostClock>,
        now: Option<u64>,
    ) -> chip::Step<()> {
        let first = self.seq;
        let mut sensed = None;
        let mut counted = None;
        let mut bracket = None;
        if let Some(clock) = clock {
            match self.kind {
                Kind::Accel => {
                    // The sensor time is read just before the FIFO's length and again just after it,
                    // the second time between two host clock readings, and only then is the FIFO read
                    // (see `sensor_clock.rs`).
                    let raw = chip::accel_sensortime(bus, self.address)?;
                    let event = self.clock.before(raw);
                    self.note_event(event);
                    counted = Some(chip::accel_fifo_bytes(bus, self.address)?);
                    let (raw, host) = sense(bus, self.address, clock)?;
                    if let (Some((middle, width)), Some(now)) = (host, now) {
                        // The length was read one transfer before the second sensor time read, and
                        // the bracket's width is one transfer: the lead is the rest of the way back
                        // to the tick's time. Bounded by a drain period, so a tick the host held up
                        // cannot push the next drain's aim out of reach.
                        let half_depth = RING as u64 * self.setting.period_ns / 2;
                        self.lead_ns = middle
                            .saturating_sub(now)
                            .saturating_sub(width)
                            .min(half_depth);
                    }
                    sensed = Some((raw, host.map(|(middle, _)| middle)));
                }
                Kind::Gyro => {
                    // The FIFO's fill is read between two host clock readings (see `gyro_clock.rs`).
                    let (frames, host) = gyro_fill(bus, self.address, clock)?;
                    counted = Some(frames);
                    bracket = host;
                }
            }
        }
        // A tick's drain with no usable bracket takes no host time: its samples are stamped from the
        // tick, and the model is given nothing from it.
        let wide = clock.is_some()
            && match self.kind {
                Kind::Accel => sensed.as_ref().is_some_and(|(_, host)| host.is_none()),
                Kind::Gyro => bracket.is_none(),
            };
        let (overflow, result) = self.pull(bus, counted);
        if overflow {
            self.pending = Some(Note::Overflow);
            // The skipped frames keep their numbers, but the sample clock is not trusted across a
            // loss: it is restarted, and its samples are stamped from the tick until it converges.
            match self.kind {
                Kind::Accel => self.clock.restart(),
                Kind::Gyro => self.gyro_clock.restart(),
            }
        }
        match self.kind {
            Kind::Accel => {
                if let Some((raw, host)) = sensed {
                    let newest = self.seq.checked_sub(1);
                    let event = self.clock.after(raw, newest, result.is_ok(), host);
                    self.note_event(event);
                }
            }
            Kind::Gyro => {
                // The count at the read is what the FIFO held plus what was drained before it. A
                // loss or a failed transfer makes the read's count unusable, so it is not observed.
                if let (Some((h0, h1)), Some(frames)) = (bracket, counted)
                    && !overflow
                    && result.is_ok()
                {
                    self.gyro_clock.observe(first + frames as u64, h0, h1);
                }
            }
        }
        // The model stamps the new samples while it has converged; otherwise, and for a drain with a
        // wide bracket, the tick's time does (see `stamp_new`).
        self.stamp_new(now, !wide);
        result
    }

    /// Records a restart of the sample clock, by name.
    fn note_event(&mut self, event: Option<Event>) {
        if let Some(event) = event {
            self.pending = Some(match event {
                Event::Reset => Note::Reset,
                Event::Jump => Note::Jump,
            });
        }
    }

    /// Stamps the samples not yet stamped, in order. The sample clock's model stamps them once it has
    /// converged, and `use_model` says whether this drain may use it (not for a wide bracket). Before
    /// that, or when the model may not be used, a tick's samples take the tick's time less the sample
    /// periods, flagged as tick time, so nothing waits for the model. A read's drain has no tick, so
    /// its samples wait for the model, or for the next tick.
    fn stamp_new(&mut self, now: Option<u64>, use_model: bool) {
        let oldest = self.seq.saturating_sub(RING as u64);
        if self.stamped < oldest {
            // The ring overwrote samples that were never stamped. A batch that had taken everything
            // stamped skips them without a loss: the loss is the restart's (an overflow, a reset, a
            // jump) or the first convergence's, before which no sample had a time.
            if self.batch_next >= self.stamped {
                self.batch_next = self.batch_next.max(oldest);
            }
            self.stamped = oldest;
        }
        let Some(newest) = self.seq.checked_sub(1) else {
            return;
        };
        let period = self.setting.period_ns;
        let mut n = self.stamped;
        while n < self.seq {
            let model = match (use_model, self.kind) {
                (false, _) => None,
                (true, Kind::Accel) => self.clock.publish(n),
                (true, Kind::Gyro) => self.gyro_clock.publish(n),
            };
            let (at_ns, tick) = match (model, now) {
                (Some(at_ns), _) => (at_ns, false),
                (None, Some(now)) => {
                    let back = newest - n;
                    (now.saturating_sub(back.saturating_mul(period)), true)
                }
                // A read's sample with no model yet: it waits for a tick.
                (None, None) => break,
            };
            self.set_stamp(n, at_ns, tick);
            n += 1;
        }
        self.stamped = n;
    }

    /// Takes the FIFO's frames into the ring. Returns whether the FIFO
    /// overflowed, and the transfer's result: what was taken is kept either way.
    /// `counted` is the accelerometer FIFO's length when the drain has read it already.
    fn pull(&mut self, bus: &mut I2c, counted: Option<usize>) -> (bool, chip::Step<()>) {
        let (address, kind) = (self.address, self.kind);
        let mut overflow = false;
        let result = match kind {
            Kind::Accel => match counted {
                Some(bytes) => Ok(bytes),
                None => chip::accel_fifo_bytes(bus, address),
            }
            .and_then(|bytes| {
                chip::drain_accel(bus, address, bytes, &mut |frame| match frame {
                    Frame::Skipped(count) => {
                        // The dropped frames are older than the next ones, so
                        // they take their numbers: stamps stay on the grid.
                        overflow = true;
                        self.seq = self.seq.saturating_add(u64::from(count));
                    }
                    Frame::Sample(raw) => self.push(raw),
                })
            }),
            Kind::Gyro => match counted {
                Some(frames) => Ok(frames),
                None => chip::gyro_fifo_frames(bus, address),
            }
            .and_then(|frames| {
                overflow = frames >= chip::GYRO_FIFO_FRAMES;
                chip::drain_gyro(bus, address, frames, &mut |raw| self.push(raw))
            }),
        };
        (overflow, result)
    }

    fn push(&mut self, raw: [i16; 3]) {
        let slot = (self.seq % RING as u64) as usize;
        self.ring[slot] = Entry {
            seq: self.seq,
            at_ns: 0,
            raw,
            ready: false,
            tick: false,
        };
        self.seq = self.seq.saturating_add(1);
    }

    /// Sets sample `n`'s stamp, and whether it is tick time.
    fn set_stamp(&mut self, n: u64, at_ns: u64, tick: bool) {
        let slot = &mut self.ring[(n % RING as u64) as usize];
        if slot.seq == n {
            slot.at_ns = at_ns;
            slot.ready = true;
            slot.tick = tick;
        }
    }

    /// Writes the next samples a batch has not taken, oldest first, into `into`: records of `RECORD_LEN`
    /// bytes, or with `stamped`, records of `STAMPED_LEN` bytes, each led by its mode (1 for tick time,
    /// 0 for the model). Returns the bytes written. A record's time is never earlier than the last one
    /// written, and `at_ns` is always a plain time.
    fn deliver(
        &mut self,
        into: &mut [u8],
        record: fn(&mut Writer<'_>, u64, Vector3) -> Result<()>,
        stamped: bool,
    ) -> usize {
        let len = if stamped { STAMPED_LEN } else { RECORD_LEN };
        let capacity = into.len() / len;
        let oldest = self.seq.saturating_sub(RING as u64);
        if self.batch_next < oldest {
            // The ring overwrote samples nobody took. A loss the drains already named (an overflow) is
            // the one health shows.
            if self.pending.is_none() {
                self.pending = Some(Note::Batch);
            }
            self.batch_next = oldest;
        }
        let mut writer = Writer::new(into);
        let mut written = 0;
        while self.batch_next < self.seq {
            let entry = self.ring[(self.batch_next % RING as u64) as usize];
            if entry.seq == self.batch_next {
                if !entry.ready || written == capacity || writer.remaining() < len {
                    break;
                }
                let at = entry.at_ns.max(self.delivered);
                let value = self.reading(entry.raw);
                if stamped && writer.write(&[u8::from(entry.tick)]).is_err() {
                    break;
                }
                if record(&mut writer, at, value).is_err() {
                    break;
                }
                self.delivered = at;
                written += 1;
            }
            self.batch_next += 1;
        }
        writer.len()
    }

    /// Whether a tick at `now` would drain the FIFO.
    fn drain_due(&self, now: u64) -> bool {
        self.phase == Phase::Ready && self.fifo && self.due.is_none_or(|due| now >= due)
    }

    /// Runs a tick: drains the FIFO if its drain is due. Returns when the next
    /// drain is due.
    fn tick(&mut self, now: u64, bus: &mut I2c, clock: &dyn HostClock) -> Option<u64> {
        if self.phase != Phase::Ready {
            return self.step_up(now, bus, clock);
        }
        if !self.fifo {
            self.due = None;
            return None;
        }
        if self.due.is_none_or(|due| now >= due) {
            if let Err(failure) = self.drain(bus, Some(clock), Some(now)) {
                self.fail(&failure);
                return self.retry_at(now);
            }
            let half_depth = RING as u64 * self.setting.period_ns / 2;
            let earliest = now.saturating_add(half_depth);
            let spread = self.spread();
            let next = match self.kind {
                // Aimed at the sample clock's phase once it has one, so the drain splits its bounds.
                // What splits them is the FIFO's length read: a sample made before it raises the
                // count and lowers the upper bound, one made after it raises the lower bound. So the
                // length read is what is put at the middle of the bounds, and the drain is due the
                // lead earlier. Aiming the tick itself there puts the length read a fixed time after
                // the middle, every drain on the same side of the sample, and on a bus where that
                // time is over a quarter of the phase's budget the bounds stop above the budget and
                // the model never publishes (B8, the BOARD-4 run: batch 44, not 14).
                Kind::Accel => self
                    .clock
                    .aim(earliest.saturating_add(self.lead_ns))
                    .map(|at| at.saturating_sub(self.lead_ns))
                    .unwrap_or(earliest.saturating_add(spread)),
                // Not aimed: the fill's bounds close on the spread of the drains' fractions.
                // The offset is not carried into the next drain: each drain's offset replaces the
                // last one, so the drains' fractions of a sample spread over the period without
                // drifting with the drain count (see `gyro_clock.rs`).
                Kind::Gyro => earliest
                    .saturating_add(spread)
                    .saturating_sub(core::mem::replace(&mut self.spread_applied, spread)),
            };
            self.due = Some(next);
        }
        self.due
    }

    /// The extra wait before the next drain, in `[0, period)`: the drain's offset on the sample grid.
    /// The accelerometer uses it until its sample clock has the bounds to aim its drains with. The
    /// gyroscope always uses it, and takes back the last offset before it adds the next (see `tick`),
    /// so the offsets do not accumulate into the drains' count. The offsets are a golden-ratio
    /// sequence, spread evenly over the period whatever the chip's rate is.
    fn spread(&mut self) -> u64 {
        /// 2^32 / the golden ratio.
        const GOLDEN: u32 = 2_654_435_769;
        self.spread = self.spread.wrapping_add(GOLDEN);
        (u64::from(self.spread) * self.setting.period_ns) >> 32
    }

    /// Records a failure. A wrong chip, or a failure while measuring, sends the
    /// die back to power-up for a later read. Any other failure is retried in
    /// place.
    fn fail(&mut self, failure: &Failure) -> Status {
        self.failed = true;
        let wrong_id = matches!(failure, Failure::WrongChip);
        self.note = text(
            self.kind,
            if wrong_id {
                Note::WrongId
            } else {
                Note::Transfer
            },
        );
        if wrong_id || self.phase == Phase::Ready {
            self.phase = Phase::Off;
            if self.kind == Kind::Gyro {
                self.gyro_clock.restart();
            }
            self.due = None;
            self.up_due = None;
            self.pending = None;
            self.shown = None;
        }
        failure.status()
    }

    /// Ends a method call: a loss found during it, or before it by a tick, is
    /// shown in health until the next call.
    fn settle(&mut self) {
        self.shown = self.pending.take();
    }

    /// Why the die is not fully working, if it is not.
    fn trouble(&self) -> Option<&'static str> {
        if self.phase != Phase::Ready {
            Some(self.note)
        } else {
            self.pending
                .or(self.shown)
                .map(|note| text(self.kind, note))
        }
    }
}

/// The gyroscope's FIFO fill, and the host times of the read: the two host clock readings around it.
/// A bracket wider than `MAX_BRACKET_NS` (the host was preempted inside the read) gives none.
fn gyro_fill(
    bus: &mut I2c,
    address: u8,
    clock: &dyn HostClock,
) -> chip::Step<(usize, Option<(u64, u64)>)> {
    let before = clock.now_ns();
    let frames = chip::gyro_fifo_frames(bus, address)?;
    let after = clock.now_ns();
    let bracket = (after >= before && after - before <= MAX_BRACKET_NS).then_some((before, after));
    Ok((frames, bracket))
}

/// The accelerometer's sensor time, and the host time of the read: the middle of the two host clock
/// readings around it, and how far apart they were. A bracket wider than `MAX_BRACKET_NS` (the host
/// was preempted inside the read) gives no host time.
fn sense(
    bus: &mut I2c,
    address: u8,
    clock: &dyn HostClock,
) -> chip::Step<(u32, Option<(u64, u64)>)> {
    let before = clock.now_ns();
    let raw = chip::accel_sensortime(bus, address)?;
    let after = clock.now_ns();
    let host = (after >= before && after - before <= MAX_BRACKET_NS)
        .then(|| (before + (after - before) / 2, after - before));
    Ok((raw, host))
}

/// A read of one die: its sample in SI units, `AGAIN` while it powers up, or
/// the failure's status.
fn read_die<const RING: usize>(die: &mut Die<RING>, bus: &mut I2c) -> Result<Vector3> {
    let out = match die.sample(bus) {
        Ok(Some(raw)) => Ok(die.reading(raw)),
        Ok(None) => Err(die.not_ready()),
        Err(failure) => Err(die.fail(&failure)),
    };
    die.settle();
    out
}

/// A batch read of one die: drains the FIFO, then writes the samples the batch
/// has not taken, stamped (with their mode) or not. `AGAIN` while the die powers up.
fn batch_die<const RING: usize>(
    die: &mut Die<RING>,
    bus: &mut I2c,
    into: &mut [u8],
    record: fn(&mut Writer<'_>, u64, Vector3) -> Result<()>,
    stamped: bool,
) -> Result<usize> {
    let out = if !die.fifo {
        Err(Status::NOT_SUPPORTED)
    } else {
        // Not ready: the tick steps the power-up, so a batch says `AGAIN` and steps nothing.
        if die.phase != Phase::Ready {
            Err(die.not_ready())
        } else {
            match die.drain(bus, None, None) {
                Err(failure) => Err(die.fail(&failure)),
                Ok(()) => Ok(die.deliver(into, record, stamped)),
            }
        }
    };
    die.settle();
    out
}

fn accel_record(out: &mut Writer<'_>, at_ns: u64, value: Vector3) -> Result<()> {
    AccelSample { at_ns, value }.encode(out)
}

fn gyro_record(out: &mut Writer<'_>, at_ns: u64, value: Vector3) -> Result<()> {
    GyroSample { at_ns, value }.encode(out)
}

/// The BMI088's two dies on one I2C bus.
#[driver("bmi088", provides = [Accelerometer, Gyroscope, Temperature])]
pub struct Bmi088 {
    #[needs]
    bus: I2c,
    /// The host clock the accelerometer's sensor time is read against.
    #[needs]
    clock: HostClockHandle,
    accel: Die<ACC_RING>,
    gyro: Die<GYRO_RING>,
}

/// The bind's one ID read, of the accelerometer die (see the crate notes): absent when the die does
/// not acknowledge its address, failed when it answers another ID (named with the one expected),
/// and failed on any other bus fault.
fn identify_at_bind(bus: &mut I2c, address: u8, cfg: &Config<'_>) -> Result<()> {
    match chip::probe(bus, address, Kind::Accel) {
        chip::Probe::Found => Ok(()),
        chip::Probe::Wrong { found, expected } => Err(cfg.refuse(
            Status::NOT_SUPPORTED,
            RefusalKind::Failed,
            format_args!(
                "the accelerometer at {address:#04x} answers ID {found:#04x}, expected {expected:#04x}"
            ),
        )),
        chip::Probe::Absent => Err(cfg.refuse(
            Status::NO_DEVICE,
            RefusalKind::Absent,
            format_args!("no device at {address:#04x}: nothing answers at its address"),
        )),
        chip::Probe::Fault(kind) => Err(cfg.refuse(
            status_of(kind),
            RefusalKind::Failed,
            format_args!("the accelerometer at {address:#04x} did not answer its ID read"),
        )),
    }
}

impl Lifecycle for Bmi088 {
    type Needs = Bmi088Needs;
    // Everything this driver does to hardware goes through its needs.
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;
    const TICKS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        calibration(cfg, Sensor::Accel)?;
        calibration(cfg, Sensor::Gyro)?;
        for key in ["mount_roll_deg", "mount_pitch_deg", "mount_yaw_deg"] {
            if let Some(degrees) = cfg.float(key)
                && Mount::from_degrees(degrees, 0.0, 0.0).is_none()
            {
                return Err(ConfigError::new(
                    key,
                    "must be a whole number of quarter turns: 0, 90, 180, 270, or their negatives",
                ));
            }
        }
        // Each range is checked at a rate the other setting never refuses (100 Hz for the
        // accelerometer, 2000 Hz for the gyroscope), so a refusal names the setting that is wrong.
        if chip::accel_setting(cfg.int("accel_range").unwrap_or(6), 100.0).is_none() {
            return Err(ConfigError::new("accel_range", "must be 3, 6, 12 or 24"));
        }
        if chip::accel_setting(
            cfg.int("accel_range").unwrap_or(6),
            cfg.float("accel_rate").unwrap_or(100.0),
        )
        .is_none()
        {
            return Err(ConfigError::new(
                "accel_rate",
                "must be 12.5, 25, 50, 100, 200, 400, 800 or 1600",
            ));
        }
        if chip::gyro_setting(cfg.int("gyro_range").unwrap_or(2000), 2000).is_none() {
            return Err(ConfigError::new(
                "gyro_range",
                "must be 125, 250, 500, 1000 or 2000",
            ));
        }
        if chip::gyro_setting(2000, cfg.int("gyro_rate").unwrap_or(2000)).is_none() {
            return Err(ConfigError::new(
                "gyro_rate",
                "must be 100, 200, 400, 1000 or 2000",
            ));
        }
        for key in ["accel_address", "gyro_address"] {
            if let Some(address) = cfg.int(key)
                && !(0x08..=0x77).contains(&address)
            {
                return Err(ConfigError::new(
                    key,
                    "must be a 7-bit address from 0x08 to 0x77",
                ));
            }
        }
        Ok(())
    }

    fn start(needs: Bmi088Needs, cfg: &Config<'_>) -> Result<Self> {
        let mut place = None;
        Self::start_in(&mut place, needs, cfg)?;
        place.ok_or(Status::IO)
    }

    /// Builds the driver where it will live. Its two FIFO rings are most of 6 KB: on a
    /// microcontroller they are filled in the driver's slot and never cross the stack.
    fn start_in(place: &mut Option<Self>, needs: Bmi088Needs, cfg: &Config<'_>) -> Result<()> {
        let fifo = match cfg.get("fifo") {
            None => false,
            Some(ConfigValue::Bool(on)) => on,
            Some(_) => {
                return Err(cfg.refuse(
                    Status::INVALID_ARGUMENT,
                    RefusalKind::Failed,
                    format_args!("the setting fifo must be true or false"),
                ));
            }
        };
        let accel = chip::accel_setting(
            int(cfg, "accel_range", 6)?,
            number(cfg, "accel_rate", 100.0)?,
        )
        .ok_or_else(|| {
            cfg.refuse(
                Status::INVALID_ARGUMENT,
                RefusalKind::Failed,
                format_args!("the accelerometer range and rate cannot be used together"),
            )
        })?;
        let gyro = chip::gyro_setting(int(cfg, "gyro_range", 2000)?, int(cfg, "gyro_rate", 2000)?)
            .ok_or_else(|| {
                cfg.refuse(
                    Status::INVALID_ARGUMENT,
                    RefusalKind::Failed,
                    format_args!("the gyroscope range and rate cannot be used together"),
                )
            })?;
        let accel_address = address(cfg, "accel_address", DEFAULT_ACCEL_ADDRESS)?;
        let gyro_address = address(cfg, "gyro_address", DEFAULT_GYRO_ADDRESS)?;
        let accel_cal = calibration(cfg, Sensor::Accel).map_err(|_| Status::INVALID_ARGUMENT)?;
        let gyro_cal = calibration(cfg, Sensor::Gyro).map_err(|_| Status::INVALID_ARGUMENT)?;
        let mount = mount(cfg).ok_or(Status::INVALID_ARGUMENT)?;
        let mut bus = needs.bus;
        identify_at_bind(&mut bus, accel_address, cfg)?;
        // Nothing fallible is left, and nothing large has been made yet.
        let driver = place.insert(Self {
            bus,
            clock: needs.clock,
            accel: Die::new(Kind::Accel, accel_address, fifo, accel),
            gyro: Die::new(Kind::Gyro, gyro_address, fifo, gyro),
        });
        driver.accel.calibration = accel_cal;
        driver.gyro.calibration = gyro_cal;
        driver.accel.mount = mount;
        driver.gyro.mount = mount;
        Ok(())
    }

    fn describe(&self, out: &mut Description) {
        // Real numbers in base units (m/s², rad/s): the values `read` returns are f32 in those, so the
        // exponent is 0. An exponent of -3 showed 1 g as 0.00981 m/s².
        // Each axis spans the die's full scale, one count is a step.
        let accel = &self.accel.setting;
        let gyro = &self.gyro.setting;
        for (name, field) in [
            ("acceleration.x", "x"),
            ("acceleration.y", "y"),
            ("acceleration.z", "z"),
        ] {
            out.add(
                Item::value(name, ACCEL_READ)
                    .unit(Unit::MetrePerSecondSquared, 0)
                    .field(field)
                    .group("acceleration")
                    .real_range(-accel.full_scale(), accel.full_scale())
                    .real_step(accel.step()),
            );
        }
        for (name, field) in [
            ("angular_rate.x", "x"),
            ("angular_rate.y", "y"),
            ("angular_rate.z", "z"),
        ] {
            out.add(
                Item::value(name, GYRO_READ)
                    .unit(Unit::RadianPerSecond, 0)
                    .field(field)
                    .group("angular_rate")
                    .real_range(-gyro.full_scale(), gyro.full_scale())
                    .real_step(gyro.step()),
            );
        }
        // The die temperature: 11 bits, 0.125 °C a count about 23 °C.
        out.add(
            Item::value("temperature", TEMP_READ)
                .unit(Unit::DegreeCelsius, 0)
                .real_range(-105.0, 150.875)
                .real_step(0.125),
        );
    }

    fn health(&self) -> Health {
        match self.accel.trouble().or_else(|| self.gyro.trouble()) {
            Some(reason) => Health::Degraded(reason),
            None => Health::Ok,
        }
    }

    /// Drains each die whose drain is due. Returns the earliest next drain.
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        // One die's drain per tick. A drain holds the bus, and the lane, for its whole read (a few
        // ms on the PIO bus); with both due the gyroscope's goes to the next tick, due at once, so
        // a read queued on the lane meanwhile waits for one drain, not two.
        let drained = self.accel.drain_due(now_ns);
        let accel = self.accel.tick(now_ns, &mut self.bus, &*self.clock);
        if drained && self.gyro.drain_due(now_ns) {
            return Some(now_ns);
        }
        let gyro = self.gyro.tick(now_ns, &mut self.bus, &*self.clock);
        match (accel, gyro) {
            (Some(a), Some(g)) => Some(a.min(g)),
            (a, g) => a.or(g),
        }
    }
}

impl Accelerometer for Bmi088 {
    fn read(&mut self) -> Result<Vector3> {
        read_die(&mut self.accel, &mut self.bus)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        batch_die(&mut self.accel, &mut self.bus, into, accel_record, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        batch_die(&mut self.accel, &mut self.bus, into, accel_record, true)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.accel.calibration.as_ref()))
    }
}

impl Gyroscope for Bmi088 {
    fn read(&mut self) -> Result<Vector3> {
        read_die(&mut self.gyro, &mut self.bus)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        batch_die(&mut self.gyro, &mut self.bus, into, gyro_record, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        batch_die(&mut self.gyro, &mut self.bus, into, gyro_record, true)
    }

    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::id_of(self.gyro.calibration.as_ref()))
    }
}

impl Temperature for Bmi088 {
    /// The die temperature from the accelerometer die, in °C: one 2-byte transfer. The chip
    /// updates it every 1.28 s, so a faster reader sees the same value again. `AGAIN` while the
    /// accelerometer powers up; a failed transfer is that die's failure, as for its reads.
    fn read(&mut self) -> Result<f32> {
        if self.accel.phase != Phase::Ready {
            return Err(self.accel.not_ready());
        }
        chip::read_temp_c(&mut self.bus, self.accel.address)
            .map_err(|failure| self.accel.fail(&failure))
    }
}

/// An integer setting, or `default` when absent. Any other type is refused.
fn int(cfg: &Config<'_>, key: &str, default: i64) -> Result<i64> {
    match cfg.get(key) {
        None => Ok(default),
        Some(ConfigValue::Int(value)) => Ok(value),
        Some(_) => Err(cfg.refuse(
            Status::INVALID_ARGUMENT,
            RefusalKind::Failed,
            format_args!("the setting {key} must be a whole number"),
        )),
    }
}

/// A number setting (an integer is accepted), or `default` when absent.
fn number(cfg: &Config<'_>, key: &str, default: f64) -> Result<f64> {
    match cfg.get(key) {
        None => Ok(default),
        Some(ConfigValue::Int(value)) => Ok(value as f64),
        Some(ConfigValue::Float(value)) => Ok(value),
        Some(_) => Err(cfg.refuse(
            Status::INVALID_ARGUMENT,
            RefusalKind::Failed,
            format_args!("the setting {key} must be a number"),
        )),
    }
}

/// A 7-bit address, or `default` when absent.
fn address(cfg: &Config<'_>, key: &str, default: u8) -> Result<u8> {
    // The range is checked by the driver's `check_config`, so this only narrows the type.
    u8::try_from(int(cfg, key, i64::from(default))?).map_err(|_| {
        cfg.refuse(
            Status::INVALID_ARGUMENT,
            RefusalKind::Failed,
            format_args!("the setting {key} must be a 7-bit address"),
        )
    })
}
