//! The `sim.camera/1` contract: a test's control of a simulated camera instance, over the daemon's
//! socket.
//!
//! The camera simulation offers these controls in process. This contract puts the same ones on
//! the socket, so a test in another process drives them the way it reaches any device. Only the
//! simulation's own builds register a device that serves it (`sim-control`), so no board's daemon
//! has one.
//!
//! A camera is named by its number: camera `n` is the one whose `camera` setting is `camN`. Every
//! method answers `NOT_FOUND` for a camera the instance does not have. Times are in nanoseconds on
//! the instance's clock.
//!
//! Each camera has its own switches: a fault, a pause or a grant on one never touches another.
//!
//! # The rendering law
//!
//! [`SimInfo::law`] names the formula the simulated sensor renders a pixel's code with, so a
//! consumer that checks brightness uses the formula for that number. A future law takes the next
//! number. A number's formula never changes.
//!
//! - [`LAW_BLACK64`] (1), LEMNOS-BLACK64:
//!   `code = clamp(round(64 + light × sensitivity × 0.5 × (exposure_us / 10000) × (gain_code / 16) × 959), 0, 1023)`.
//!   The black level is 64 and the span above it is 959. At 10 ms and 1x, a light of 1.0 at
//!   sensitivity 1.0 reads 543.5 (64 + 479.5).

#![no_std]

use lemnos_core::{Decode, Encode, Reader, Result, Shape, Status, Writer, contract};

/// LEMNOS-BLACK64: the rendering law with a black level of 64 and a span of 959 (see the crate
/// docs).
pub const LAW_BLACK64: u8 = 1;

/// The longest wait [`SimCamera::latched`] takes, in milliseconds. A call runs on its device's
/// lane under the host's call deadline (2 s by default), and a call past that deadline gets its
/// lane abandoned. So a longer wait is refused, and a caller that wants to wait longer calls again.
pub const MAX_LATCH_WAIT_MS: u32 = 1000;

/// The bytes of a log record's header: the device name's length and the method name's length,
/// one byte each.
pub const LOG_HEADER: usize = 2;

/// How the instance's receivers make their frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Pace {
    /// One frame per [`SimCamera::grant`]: a granted frame waits for a free buffer.
    Lockstep = 0,
    /// On demand: a frame is made as soon as a buffer is free, at the camera's next start.
    #[default]
    Free = 1,
    /// On the frame period, against the clock: a frame due with no free buffer is dropped and
    /// counted.
    Real = 2,
}

/// A sensor fault, as [`SimCamera::sensor_fault`] sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum SensorFault {
    /// No fault: clears a `Failed` one.
    #[default]
    None = 0,
    /// The sensor's driver reports `Failed` health on its tick and refuses calls with `IO`, and
    /// the camera makes no frames, until the fault is cleared. The sensor stays bound and its
    /// stream stays attached.
    Failed = 1,
    /// The sensor is gone from its bus until the fault is cleared: it reports `Gone`, and the host's
    /// binds of it find no device until then. Cleared, a bind finds it, and its sequence restarts.
    Gone = 2,
}

macro_rules! wire_enum {
    ($name:ident { $($variant:ident = $value:literal),* $(,)? }) => {
        impl Encode for $name {
            const SHAPE: Shape = Shape::U8;
            fn encode(&self, out: &mut Writer<'_>) -> Result<()> {
                (*self as u8).encode(out)
            }
        }

        impl Decode<'_> for $name {
            fn decode(from: &mut Reader<'_>) -> Result<Self> {
                match u8::decode(from)? {
                    $($value => Ok(Self::$variant),)*
                    _ => Err(Status::INVALID_ARGUMENT),
                }
            }
        }
    };
}

wire_enum!(Pace { Lockstep = 0, Free = 1, Real = 2 });
wire_enum!(SensorFault { None = 0, Failed = 1, Gone = 2 });

/// The instance as a whole.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SimInfo {
    /// The cameras: `cam0` up to `cam{cameras - 1}`.
    pub cameras: u8,
    pub pace: Pace,
    /// The clock is the instance's own and moves only by [`SimCamera::advance_to`] and by the
    /// frames a lock-step or free pace makes. Otherwise it is the host's `CLOCK_MONOTONIC`.
    pub injected_clock: bool,
    /// Frames are in dma-bufs (otherwise in memfds).
    pub dma_buf: bool,
    /// The rendering law's number ([`LAW_BLACK64`]).
    pub law: u8,
    /// The black level of that law, in codes.
    pub black: u16,
    /// The first camera's sensitivity to red, green and blue, in thousandths.
    pub sensitivity_milli: [u16; 3],
}

/// The codes in force on one frame.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Codes {
    /// Exposure, in sixteenths of a line.
    pub exposure: u32,
    /// The analogue gain code (16 is 1x).
    pub analogue_gain: u32,
    /// Frame length, in lines.
    pub frame_length: u32,
}

/// The last code written to each lane, whether it has landed or not. `None` for a lane never
/// written since the mode was selected.
#[derive(Encode, Decode, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Written {
    pub exposure: Option<u32>,
    pub analogue_gain: Option<u32>,
    pub frame_length: Option<u32>,
}

/// One record of [`SimCamera::take_log`]: a `camera.sensor/1` or `camera.receiver/1` call, by the
/// device it was made on and the method's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogRecord<'a> {
    pub device: &'a str,
    pub method: &'a str,
}

/// The bytes a record takes in the log.
#[must_use]
pub const fn log_record_len(device: &str, method: &str) -> usize {
    LOG_HEADER + device.len() + method.len()
}

/// Writes one record at the start of `into`: the device name's length, the method name's length,
/// then the two names. Returns its length. `INVALID_ARGUMENT` for a name over 255 bytes,
/// `BUFFER_TOO_SMALL` when it does not fit.
pub fn write_log_record(record: &LogRecord<'_>, into: &mut [u8]) -> Result<usize> {
    let (device, method) = (record.device.as_bytes(), record.method.as_bytes());
    let (Ok(d), Ok(m)) = (u8::try_from(device.len()), u8::try_from(method.len())) else {
        return Err(Status::INVALID_ARGUMENT);
    };
    let len = log_record_len(record.device, record.method);
    let out = into.get_mut(..len).ok_or(Status::BUFFER_TOO_SMALL)?;
    out[0] = d;
    out[1] = m;
    out[LOG_HEADER..LOG_HEADER + device.len()].copy_from_slice(device);
    out[LOG_HEADER + device.len()..].copy_from_slice(method);
    Ok(len)
}

/// The records in a log [`SimCamera::take_log`] answered, in order.
#[derive(Debug, Clone)]
pub struct LogRecords<'a> {
    rest: &'a [u8],
}

/// Reads the records of a log. A record cut short, or with a name that is not UTF-8, ends the
/// reading with `INVALID_ARGUMENT`.
#[must_use]
pub const fn read_log(log: &[u8]) -> LogRecords<'_> {
    LogRecords { rest: log }
}

impl<'a> Iterator for LogRecords<'a> {
    type Item = Result<LogRecord<'a>>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.rest.is_empty() {
            return None;
        }
        let rest = self.rest;
        self.rest = &[];
        let [d, m, ..] = *rest else {
            return Some(Err(Status::INVALID_ARGUMENT));
        };
        let (d, m) = (usize::from(d), usize::from(m));
        let Some(names) = rest.get(LOG_HEADER..LOG_HEADER + d + m) else {
            return Some(Err(Status::INVALID_ARGUMENT));
        };
        let (device, method) = names.split_at(d);
        let (Ok(device), Ok(method)) = (core::str::from_utf8(device), core::str::from_utf8(method))
        else {
            return Some(Err(Status::INVALID_ARGUMENT));
        };
        self.rest = &rest[LOG_HEADER + d + m..];
        Some(Ok(LogRecord { device, method }))
    }
}

#[contract("sim.camera", version = 1, kind = "other")]
pub trait SimCamera {
    /// The instance: its cameras, pace, clock, memory and rendering law.
    #[method(1)]
    fn info(&mut self) -> Result<SimInfo>;
    /// Sets the pace. `BUSY` while a receiver runs.
    #[method(2)]
    fn set_pace(&mut self, pace: Pace) -> Result<()>;
    /// The instance's clock now.
    #[method(3)]
    fn now(&mut self) -> Result<u64>;
    /// Moves the injected clock on to `ns`. A time not later than now changes nothing.
    /// `FAILED_PRECONDITION` when the instance runs on the host's clock.
    #[method(4)]
    fn advance_to(&mut self, ns: u64) -> Result<()>;
    /// Lock-step: grants the camera's next frame, and answers the frame's sequence. Grants made
    /// before the receiver starts are its first frames. `FAILED_PRECONDITION` in another pace.
    #[method(5)]
    fn grant(&mut self, camera: u8) -> Result<u64>;
    /// Waits until frame `frame` has begun, and answers the codes in force on it: a value written
    /// during frame `w` with a delay of `d` shows from `w + d`, and one set before the stream
    /// starts shows on frame 0.
    ///
    /// - `TIMED_OUT`: it has not begun within `timeout_ms`. Call again to wait longer.
    /// - `NOT_FOUND`: it began and has passed out of the last 16 frames kept (as
    ///   [`SimCamera::frame_codes`] answers `None`). Calling again can never answer it.
    /// - `INVALID_ARGUMENT`: a `timeout_ms` over [`MAX_LATCH_WAIT_MS`]. The call runs under the
    ///   host's call deadline (2 s by default), and a wait past it gets the lane abandoned.
    #[method(6)]
    fn latched(&mut self, camera: u8, frame: u64, timeout_ms: u32) -> Result<Codes>;
    /// Pauses (`true`) or resumes the camera's receiver. A paused receiver makes no frames and
    /// raises no fault. Pausing forgets the frame [`SimCamera::stalled_from`] answered for an
    /// earlier pause; resuming does not.
    #[method(7)]
    fn pause(&mut self, camera: u8, on: bool) -> Result<()>;
    /// The first frame the receiver left unmade since it was last paused, `None` when it has made
    /// every frame since. It stays until the next pause: resuming, stopping or starting the
    /// receiver keeps it.
    ///
    /// A paused receiver still takes the starts its pace gives it, and makes none of them. The
    /// first one it takes is the frame named: the sequence it would have made next.
    /// - `Free`: the first start taken while paused. A start is taken only with a buffer free for
    ///   it (behind a front end, a queued front-end job), so it stays `None` until a frame is asked
    ///   for.
    /// - `Real`: the first frame due on the period after the pause.
    /// - `Lockstep`: the first grant taken while paused. With no grant, it stays `None`.
    #[method(8)]
    fn stalled_from(&mut self, camera: u8) -> Result<Option<u64>>;
    /// The receiver's next `n` starts are refused with `IO`.
    #[method(9)]
    fn fail_starts(&mut self, camera: u8, n: u32) -> Result<()>;
    /// The receiver reports `Gone` from now on. The board's `auto_off_after` applies.
    #[method(10)]
    fn receiver_gone(&mut self, camera: u8) -> Result<()>;
    /// Sets or clears the sensor's fault (see [`SensorFault`]).
    #[method(11)]
    fn sensor_fault(&mut self, camera: u8, fault: SensorFault) -> Result<()>;
    /// The receiver's next tick ends its frame stream's consumer.
    #[method(12)]
    fn fault_consumer(&mut self, camera: u8) -> Result<()>;
    /// The codes in force on frame `frame`, `None` when it is not among the last 16 begun.
    #[method(13)]
    fn frame_codes(&mut self, camera: u8, frame: u64) -> Result<Option<Codes>>;
    /// The last code written to each lane, landed or not.
    #[method(14)]
    fn last_written(&mut self, camera: u8) -> Result<Written>;
    /// The sensor driver's writes: a group or an immediate write is one.
    #[method(15)]
    fn writes(&mut self, camera: u8) -> Result<u64>;
    /// The instance's log of `camera.sensor/1` and `camera.receiver/1` calls in arrival order, as
    /// records ([`read_log`]), and its length. The records answered are taken off the log; those
    /// that did not fit stay for the next call. `BUFFER_TOO_SMALL` when not even the first fits.
    #[method(16)]
    fn take_log(&mut self, #[out(bytes)] into: &mut [u8]) -> Result<usize>;
    /// Holds up (`true`) or lets go on the camera's receiver, as its consumer would by holding
    /// every buffer past the driver's bound: held, it makes no frames and reports health `Held`,
    /// so the host says the stall is the consumer's (producer state held by consumer). Let go, it
    /// makes frames again. The first frame it left unmade is answered by
    /// [`SimCamera::stalled_from`], as for a pause.
    #[method(17)]
    #[added]
    fn hold(&mut self, camera: u8, on: bool) -> Result<()>;
}
