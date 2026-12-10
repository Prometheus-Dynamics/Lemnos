//! Drivers with no hardware behind them, for testing the host and the tools
//! built on it. Each reads its value from `config`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use lemnos_contract_fan::Fan;
use lemnos_contract_temperature::Temperature;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_contract_magnetometer::Magnetometer;

use lemnos_axis_cal::{Correction, Sensor as AxisSensor};

pub mod probe;
use lemnos_core::{
    Config, ConfigError, Description, HostClockHandle, HostOwned, Item, Key, Kind, Lifecycle,
    MethodId, RefusalKind, Result, Status, Unit, Vector3, contract, driver,
};
pub use probe::FakeProbe;

/// `example.counter/1`: a contract the tools have no code for.
#[contract("example.counter", version = 1)]
pub trait Counter {
    #[method(1)]
    fn get(&mut self) -> Result<u32>;
    #[method(2)]
    fn set(&mut self, value: u32) -> Result<()>;
    /// The value, without counting.
    #[method(7)]
    fn peek(&mut self) -> Result<u32>;
    /// Panics, to exercise containment.
    #[method(3)]
    fn crash(&mut self) -> Result<()>;
    /// Never comes back until released, to exercise deadlines.
    #[method(4)]
    fn hang(&mut self, millis: u32) -> Result<()>;
    /// Fails like a bus that stopped answering.
    #[method(5)]
    fn fail(&mut self) -> Result<()>;
    #[method(6)]
    fn dump(&mut self, #[out(bytes)] into: &mut [u8]) -> Result<usize>;
}

fn vector(cfg: &Config<'_>, scale: f32) -> Vector3 {
    let axis = |key| cfg.float(key).unwrap_or(0.0) as f32 * scale;
    Vector3 {
        x: axis("x"),
        y: axis("y"),
        z: axis("z"),
    }
}

/// The unit's calibration of `sensor` in a fake's settings (`lemnos-axis-cal`), as a sensor driver
/// reads it.
fn calibration<'a>(
    cfg: &Config<'a>,
    sensor: AxisSensor,
) -> core::result::Result<Option<Correction>, ConfigError<'a>> {
    Correction::from_settings(sensor, |key| cfg.float(key))
        .map_err(|e| ConfigError::new(e.key(), e.words()))
}

/// The settings a vector fake takes: its value, its refusals, and its sensor's calibration.
fn check_vector<'a>(
    cfg: &Config<'a>,
    sensor: AxisSensor,
) -> core::result::Result<(), ConfigError<'a>> {
    let mut keys = vec![
        Key::optional("x", Kind::Float),
        Key::optional("y", Kind::Float),
        Key::optional("z", Kind::Float),
        Key::optional("refuse", Kind::Bool),
        Key::optional("refusal", Kind::Str),
    ];
    keys.extend(
        sensor
            .keys()
            .iter()
            .map(|key| Key::optional(key, Kind::Float)),
    );
    cfg.check_keys(&keys)?;
    calibration(cfg, sensor).map(drop)
}

macro_rules! fake_vector {
    ($name:ident, $needs:ident, $tag:literal, $contract:ident, $sensor:ident, $unit:ident $(, $clock:ident)?, { $($extra:tt)* }) => {
        /// A fake whose value is its settings' `x`, `y` and `z`, through the unit's calibration
        /// when the settings give one.
        #[driver($tag, provides = [$contract])]
        pub struct $name {
            $(
                /// The host clock a stamped read is stamped from.
                #[needs]
                $clock: HostClockHandle,
            )?
            value: Vector3,
            calibration: Option<Correction>,
        }

        impl Lifecycle for $name {
            type Needs = $needs;

            fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
                check_vector(cfg, AxisSensor::$sensor)
            }

            #[allow(unused_variables, reason = "only a fake with a clock takes anything from its needs")]
            fn start(needs: $needs, cfg: &Config<'_>) -> Result<Self> {
                if cfg.bool("refuse").unwrap_or(false) {
                    return Err(Status::IO);
                }
                // `refusal = "absent"` or `"failed"`: the bind is refused with that kind, as a driver
                // says it with `Config::refuse`. Any other word is a setting the driver does not take.
                if let Some(word) = cfg.str("refusal") {
                    let (status, kind) = match word {
                        "absent" => (Status::NO_DEVICE, RefusalKind::Absent),
                        "failed" => (Status::IO, RefusalKind::Failed),
                        _ => return Err(Status::INVALID_ARGUMENT),
                    };
                    return Err(cfg.refuse(status, kind, format_args!("fake refusal: {word}")));
                }
                let calibration = calibration(cfg, AxisSensor::$sensor)
                    .map_err(|_| Status::INVALID_ARGUMENT)?;
                let raw = vector(cfg, 1.0);
                let [x, y, z] = lemnos_axis_cal::apply(calibration.as_ref(), [raw.x, raw.y, raw.z]);
                Ok(Self {
                    $($clock: needs.$clock,)?
                    value: Vector3 { x, y, z },
                    calibration,
                })
            }

            fn describe(&self, out: &mut Description) {
                let read = MethodId {
                    contract: 0,
                    method: 1,
                };
                for (name, field) in [("x", "x"), ("y", "y"), ("z", "z")] {
                    out.add(Item::value(name, read).unit(Unit::$unit, 0).field(field).group($tag));
                }
            }
        }

        impl $contract for $name {
            fn read(&mut self) -> Result<Vector3> {
                Ok(self.value)
            }

            fn calibration(&mut self) -> Result<u32> {
                Ok(lemnos_axis_cal::id_of(self.calibration.as_ref()))
            }
            $($extra)*
        }
    };
}

// A fake has one value, not a stream, so it has no batches.
fake_vector!(
    FakeAccelerometer,
    FakeAccelerometerNeeds,
    "fake-accelerometer",
    Accelerometer,
    Accel,
    MetrePerSecondSquared,
    {
        fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
            Err(Status::NOT_SUPPORTED)
        }
        fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
            Err(Status::NOT_SUPPORTED)
        }
    }
);
fake_vector!(
    FakeGyroscope,
    FakeGyroscopeNeeds,
    "fake-gyroscope",
    Gyroscope,
    Gyro,
    RadianPerSecond,
    {
        fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
            Err(Status::NOT_SUPPORTED)
        }
        fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
            Err(Status::NOT_SUPPORTED)
        }
    }
);
fake_vector!(
    FakeMagnetometer,
    FakeMagnetometerNeeds,
    "fake-magnetometer",
    Magnetometer,
    Mag,
    Tesla,
    clock,
    {
        fn read_stamped(&mut self) -> Result<lemnos_contract_magnetometer::Sample> {
            Ok(lemnos_contract_magnetometer::Sample {
                at_ns: self.clock.now_ns(),
                value: self.value,
            })
        }
    }
);

/// A fake accelerometer that takes samples at its own rate, as a chip with its own clock does: `read`
/// answers the newest sample, and a new sample is there every `1 / rate_hz` seconds from the bind
/// (`rate_hz`, default 100). Sample `n` reads `x = y = z = n`, so each sample differs from the one
/// before. It is how the bridge's sample-series publishing is tested: a reader at the read floor sees
/// every sample, and a reader at a slower period sees one in many.
#[driver("fake-sampled-accelerometer", provides = [Accelerometer])]
pub struct FakeSampledAccelerometer {
    started: std::time::Instant,
    rate_hz: u64,
}

impl Lifecycle for FakeSampledAccelerometer {
    type Needs = FakeSampledAccelerometerNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[Key::optional("rate_hz", Kind::Int)])
    }

    fn start(_needs: FakeSampledAccelerometerNeeds, cfg: &Config<'_>) -> Result<Self> {
        let rate_hz = cfg.int("rate_hz").unwrap_or(100);
        if rate_hz <= 0 {
            return Err(Status::INVALID_ARGUMENT);
        }
        Ok(Self {
            started: std::time::Instant::now(),
            rate_hz: rate_hz as u64,
        })
    }

    fn describe(&self, out: &mut Description) {
        let read = MethodId {
            contract: 0,
            method: 1,
        };
        for name in ["x", "y", "z"] {
            out.add(
                Item::value(name, read)
                    .unit(Unit::MetrePerSecondSquared, 0)
                    .field(name),
            );
        }
    }
}

impl Accelerometer for FakeSampledAccelerometer {
    fn read(&mut self) -> Result<Vector3> {
        let elapsed = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let n = elapsed / (1_000_000_000 / self.rate_hz).max(1);
        let n = n as f32;
        Ok(Vector3 { x: n, y: n, z: n })
    }

    fn read_batch(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    fn read_batch_stamped(&mut self, _into: &mut [u8]) -> Result<usize> {
        Err(Status::NOT_SUPPORTED)
    }

    /// It takes no calibration.
    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::UNCALIBRATED)
    }
}

/// How many counters have bound, across the process.
pub static COUNTER_BINDS: AtomicU32 = AtomicU32::new(0);

#[driver("fake-counter", provides = [Counter])]
pub struct FakeCounter {
    value: u32,
    /// When it bound: the clock the two `again` windows below are measured on.
    started: std::time::Instant,
    /// `again_until_ms`: `get` answers `AGAIN` for this long after the bind, as a sensor does while
    /// it powers up. Zero (the default) means never.
    again_until_ms: u64,
    /// `again_from_ms`: `get` answers `AGAIN` from this long after the bind on, as a sensor that
    /// stops answering does. Unset means never.
    again_from_ms: Option<u64>,
}

impl FakeCounter {
    /// Whether `get` answers `AGAIN` now: inside the power-up window, or past the point where the
    /// device stops answering.
    fn answering_again(&self) -> bool {
        let elapsed = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        elapsed < self.again_until_ms || self.again_from_ms.is_some_and(|from| elapsed >= from)
    }
}

impl Lifecycle for FakeCounter {
    type Needs = FakeCounterNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[
            Key::optional("start", Kind::Int),
            Key::optional("again_until_ms", Kind::Int),
            Key::optional("again_from_ms", Kind::Int),
        ])
    }

    fn start(_needs: FakeCounterNeeds, cfg: &Config<'_>) -> Result<Self> {
        COUNTER_BINDS.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            value: cfg.int("start").unwrap_or(0) as u32,
            started: std::time::Instant::now(),
            again_until_ms: cfg.int("again_until_ms").unwrap_or(0).max(0) as u64,
            again_from_ms: cfg.int("again_from_ms").map(|ms| ms.max(0) as u64),
        })
    }

    fn describe(&self, out: &mut Description) {
        let id = |method| MethodId {
            contract: 0,
            method,
        };
        out.add(
            Item::value("count", id(1))
                .dimensionless()
                .range(0, i64::from(u32::MAX)),
        );
        out.add(Item::control("target", id(2)).dimensionless());
        out.add(Item::action("crash", id(3)));
    }
}

impl Counter for FakeCounter {
    fn get(&mut self) -> Result<u32> {
        if self.answering_again() {
            return Err(Status::AGAIN);
        }
        self.value += 1;
        Ok(self.value)
    }

    fn set(&mut self, value: u32) -> Result<()> {
        self.value = value;
        Ok(())
    }

    fn peek(&mut self) -> Result<u32> {
        Ok(self.value)
    }

    fn crash(&mut self) -> Result<()> {
        panic!("deliberate driver panic");
    }

    fn hang(&mut self, millis: u32) -> Result<()> {
        std::thread::sleep(Duration::from_millis(u64::from(millis)));
        Ok(())
    }

    fn fail(&mut self) -> Result<()> {
        Err(Status::IO)
    }

    fn dump(&mut self, into: &mut [u8]) -> Result<usize> {
        let n = into.len().min(4);
        into[..n].copy_from_slice(&self.value.to_le_bytes()[..n]);
        Ok(n)
    }
}

/// The accelerometer contract's `read` (method 1), which the gyroscope's read shares.
const ACCEL_READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

/// The sample period of a FIFO at 200 Hz, in nanoseconds: what the stamps are spaced by.
const FIFO_PERIOD_NS: u64 = 5_000_000;
/// The drain periods the driver's tick uses at 200 Hz: half each die's FIFO depth. The accelerometer's
/// FIFO holds 146 frames (73 frames, 365 ms) and the gyroscope's 100 (50 frames, 250 ms).
const ACCEL_DRAIN_PERIOD_NS: u64 = 365_000_000;
const GYRO_DRAIN_PERIOD_NS: u64 = 250_000_000;
/// The tick drains before each die's model publishes, as the driver's: 16 host-timed batches for the
/// accelerometer and 64 reads for the gyroscope (the least the driver takes; see `drivers/bmi088`).
const ACCEL_CONVERGE_TICKS: u32 = 16;
const GYRO_CONVERGE_TICKS: u32 = 64;
const FIFO_DEPTH: usize = 256;

/// How a fake FIFO stamps its samples.
///
/// `Model` stamps each sample at its own time on the chip's clock from the first sample, as the driver's
/// sample clock does once it has converged. `Tick` stamps the way the driver did before that model: each
/// sample waits for the next tick, and takes the tick's host time less the nominal periods back from the
/// newest sample, flagged as tick time (the record's mode byte is 1). `Bind` is the driver from its bind:
/// tick time until the model converges (`converge_ticks` tick drains), then the model, and a record is
/// never earlier than the one delivered before it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Stamps {
    Model,
    Tick,
    Bind,
}

/// A fault planted in the stamps, which a capture's checks must catch (`fault` in the config).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Planted {
    None,
    /// The third tick's samples are stamped three periods early, so its oldest is earlier than the record
    /// before it: a backwards stamp in tick time. Inside the tick-time bound, so only the order fails.
    TickBackwards,
    /// Every tick-time stamp is two drain periods old: beyond what tick time can be held to. In order.
    TickStale,
    /// One sample is lost once the model stamps: a gap of two periods between two model records.
    ModelGap,
}

/// The model sample at which `Planted::ModelGap` loses one: 2 s of model records in.
const MODEL_GAP_AT: u64 = 400;

/// One sample in a fake FIFO's queue.
#[derive(Clone, Copy)]
struct Queued {
    /// Sequence number, counted from the first sample the chip took.
    seq: u64,
    /// The stamp, once it has one: the time and whether it is tick time.
    stamp: Option<(u64, bool)>,
    /// A planted stamp: delivered as it is, not held to the record before it.
    planted: bool,
}

/// A fake FIFO's sample stream, shared by the fake accelerometer and gyroscope.
///
/// The chip takes a sample every `FIFO_PERIOD_NS / (1 + oscillator_ppm / 1e6)` on its own oscillator, from
/// the first tick. The FIFO is read at the time of the read (the samples up to the host's time, which
/// is the ticks' clock carried on by the monotonic clock), as the driver's read does. `stamp_error_ppm` is a planted error on the model's stamps: a rate error the checks must catch,
/// and 0 for a correct model. `stamp_offset_ms` is a planted constant offset on the model's stamps.
/// `fault` plants one of [`Planted`]. `torn` answers every batch one byte too long, and `fail` refuses
/// every batch with `IO`: the faults a capture must report.
struct Fifo {
    value: Vector3,
    torn: bool,
    fail: bool,
    stamps: Stamps,
    planted: Planted,
    true_period_ns: f64,
    stamp_factor: f64,
    /// The planted constant offset of the model's stamps, ns.
    stamp_offset_ns: i64,
    /// The tick's drain period, and the tick drains before the model publishes (`Stamps::Bind`).
    drain_period_ns: u64,
    converge_ticks: u32,
    /// Tick drains so far, and when the next is due: the host may tick sooner (after a call, or for
    /// another device), and a tick before the drain is due drains nothing, as the driver's does not.
    ticks: u32,
    due: Option<u64>,
    /// Samples the model has stamped so far.
    modelled: u64,
    /// The host time of the chip's first sample: the first tick's time (`None` until the first tick).
    origin: Option<u64>,
    /// Samples the chip has taken so far.
    taken: u64,
    queue: std::collections::VecDeque<Queued>,
    /// When this FIFO was made, and the host's time then, as the ticks give it: the host's time now is this
    /// offset plus the time since. A host that ticks late hands over a time that is already old, so the offset
    /// is the largest any tick gave: the tick that came soonest after the host read its clock.
    made: std::time::Instant,
    offset_ns: Option<u64>,
    /// The last stamp a batch wrote: no later record is earlier, as the driver holds it.
    delivered: u64,
}

/// The keys every fake FIFO reads.
const FIFO_KEYS: &[Key] = &[
    Key::optional("x", Kind::Float),
    Key::optional("y", Kind::Float),
    Key::optional("z", Kind::Float),
    Key::optional("torn", Kind::Bool),
    Key::optional("fail", Kind::Bool),
    Key::optional("oscillator_ppm", Kind::Float),
    Key::optional("stamp_error_ppm", Kind::Float),
    Key::optional("stamp_offset_ms", Kind::Float),
    Key::optional("stamps", Kind::Str),
    Key::optional("converge_ticks", Kind::Int),
    Key::optional("fault", Kind::Str),
];

/// Checks a fake FIFO's settings: the keys, and the names `stamps` and `fault` take.
fn check_fifo<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
    cfg.check_keys(FIFO_KEYS)?;
    match cfg.str("stamps") {
        None | Some("model") | Some("tick") | Some("bind") => {}
        Some(_) => {
            return Err(ConfigError::new(
                "stamps",
                "must be \"model\", \"tick\" or \"bind\"",
            ));
        }
    }
    match cfg.str("fault") {
        None | Some("tick-backwards") | Some("tick-stale") | Some("model-gap") => {}
        Some(_) => {
            return Err(ConfigError::new(
                "fault",
                "must be \"tick-backwards\", \"tick-stale\" or \"model-gap\"",
            ));
        }
    }
    if cfg.int("converge_ticks").is_some_and(|n| n < 1) {
        return Err(ConfigError::new("converge_ticks", "must be at least 1"));
    }
    Ok(())
}

impl Fifo {
    fn new(cfg: &Config<'_>, drain_period_ns: u64, converge_ticks: u32) -> Self {
        let ppm = cfg.float("oscillator_ppm").unwrap_or(0.0);
        let planted = cfg.float("stamp_error_ppm").unwrap_or(0.0);
        Self {
            value: vector(cfg, 1.0),
            torn: cfg.bool("torn").unwrap_or(false),
            fail: cfg.bool("fail").unwrap_or(false),
            stamps: match cfg.str("stamps") {
                Some("tick") => Stamps::Tick,
                Some("bind") => Stamps::Bind,
                _ => Stamps::Model,
            },
            planted: match cfg.str("fault") {
                Some("tick-backwards") => Planted::TickBackwards,
                Some("tick-stale") => Planted::TickStale,
                Some("model-gap") => Planted::ModelGap,
                _ => Planted::None,
            },
            true_period_ns: FIFO_PERIOD_NS as f64 / (1.0 + ppm / 1e6),
            stamp_factor: 1.0 + planted / 1e6,
            stamp_offset_ns: (cfg.float("stamp_offset_ms").unwrap_or(0.0) * 1e6) as i64,
            drain_period_ns,
            converge_ticks: cfg
                .int("converge_ticks")
                .map_or(converge_ticks, |n| n.clamp(1, i64::from(u32::MAX)) as u32),
            ticks: 0,
            due: None,
            modelled: 0,
            origin: None,
            taken: 0,
            queue: std::collections::VecDeque::new(),
            made: std::time::Instant::now(),
            offset_ns: None,
            delivered: 0,
        }
    }

    /// The host's time now, on the clock the ticks are given on: the offset the ticks have shown, moved on by the
    /// time since this FIFO was made. Zero before the first tick.
    fn now_ns(&self) -> u64 {
        self.offset_ns
            .map(|offset| offset.saturating_add(self.made.elapsed().as_nanos() as u64))
            .unwrap_or(0)
    }

    /// Whether the model stamps the samples now: always in `Model`, never in `Tick`, and in `Bind` once
    /// `converge_ticks` ticks have drained.
    fn model_now(&self) -> bool {
        match self.stamps {
            Stamps::Model => true,
            Stamps::Tick => false,
            Stamps::Bind => self.ticks >= self.converge_ticks,
        }
    }

    /// The model's stamp of a sample taken at `true_ns`: its own time, with the planted rate error and
    /// offset.
    fn model_stamp(&self, origin: u64, true_ns: u64) -> u64 {
        let at = origin + ((true_ns - origin) as f64 * self.stamp_factor).round() as u64;
        at.saturating_add_signed(self.stamp_offset_ns)
    }

    /// The true time of sample `seq`.
    fn true_ns(&self, origin: u64, seq: u64) -> u64 {
        origin + (seq as f64 * self.true_period_ns).round() as u64
    }

    /// The chip takes every sample up to `upto`, and each is stamped as the mode says.
    fn take_until(&mut self, upto: u64) {
        let Some(origin) = self.origin else { return };
        loop {
            let true_ns = self.true_ns(origin, self.taken);
            if true_ns > upto {
                break;
            }
            let seq = self.taken;
            self.taken += 1;
            let stamp = if self.model_now() {
                self.modelled += 1;
                if self.planted == Planted::ModelGap && self.modelled == MODEL_GAP_AT {
                    // The planted loss: the chip took the sample, and it never reaches a batch.
                    continue;
                }
                Some((self.model_stamp(origin, true_ns), false))
            } else {
                None
            };
            if self.queue.len() == FIFO_DEPTH {
                self.queue.pop_front();
            }
            self.queue.push_back(Queued {
                seq,
                stamp,
                planted: false,
            });
        }
    }

    /// A tick: the first tick sets the chip's origin. A tick at or after the drain's due time is a tick
    /// drain: the samples due are taken, and the samples still waiting for a stamp take the model's, on
    /// the drain the model converges at, or else this tick's time less the nominal periods back from the
    /// newest, as tick time. Returns when the next drain is due.
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let origin = *self.origin.get_or_insert(now_ns);
        let offset = now_ns.saturating_sub(self.made.elapsed().as_nanos() as u64);
        self.offset_ns = Some(self.offset_ns.map_or(offset, |known| known.max(offset)));
        if self.due.is_some_and(|due| now_ns < due) {
            return self.due;
        }
        self.due = Some(now_ns.saturating_add(self.drain_period_ns));
        self.ticks = self.ticks.saturating_add(1);
        let model = self.model_now();
        self.take_until(now_ns);
        let Some(newest) = self.queue.back().map(|q| q.seq) else {
            return self.due;
        };
        let (shift, planted) = match self.planted {
            Planted::TickBackwards if self.ticks == 3 => (3 * FIFO_PERIOD_NS, true),
            Planted::TickStale => (2 * self.drain_period_ns, false),
            _ => (0, false),
        };
        for i in 0..self.queue.len() {
            let entry = self.queue[i];
            if entry.stamp.is_some() {
                continue;
            }
            let stamp = if model {
                (
                    self.model_stamp(origin, self.true_ns(origin, entry.seq)),
                    false,
                )
            } else {
                let back = newest - entry.seq;
                let at = now_ns.saturating_sub(back.saturating_mul(FIFO_PERIOD_NS));
                (at.saturating_sub(shift), true)
            };
            self.queue[i].stamp = Some(stamp);
            self.queue[i].planted = planted && stamp.1;
        }
        self.due
    }

    /// Writes the stamped samples that fit, oldest first: records of `RECORD_LEN` bytes, or with `stamped`
    /// records of `STAMPED_RECORD_LEN` bytes, each led by its mode byte (1 tick time, 0 the model).
    /// The FIFO is taken up to the read's time first, as the driver's read takes it. A record is never
    /// earlier than the one written before it, as the driver holds it, unless its stamp is a planted one or
    /// the stamping is the pre-fix `Tick`, which did not hold.
    fn batch(&mut self, into: &mut [u8], stamped: bool) -> Result<usize> {
        use lemnos_core::{Encode, Writer};
        if self.fail {
            return Err(Status::IO);
        }
        let now = self.now_ns();
        self.take_until(now);
        let record = if stamped {
            lemnos_contract_accelerometer::STAMPED_RECORD_LEN
        } else {
            lemnos_contract_accelerometer::RECORD_LEN
        };
        let mut used = 0;
        while let Some(entry) = self.queue.front().copied() {
            // A sample waiting for the next tick ends the batch: the stamps are in order.
            let Some((at_ns, tick)) = entry.stamp else {
                break;
            };
            if used + record > into.len() {
                break;
            }
            // The driver holds a record to the one before it. The pre-fix stamping (`Tick`) did not.
            let at_ns = if entry.planted || self.stamps == Stamps::Tick {
                at_ns
            } else {
                at_ns.max(self.delivered)
            };
            let sample = lemnos_contract_accelerometer::Sample {
                at_ns,
                value: self.value,
            };
            let mut at = used;
            if stamped {
                into[at] = u8::from(tick);
                at += 1;
            }
            let mut writer = Writer::new(&mut into[at..used + record]);
            sample
                .encode(&mut writer)
                .map_err(|_| Status::INVALID_ARGUMENT)?;
            self.delivered = at_ns;
            self.queue.pop_front();
            used += record;
        }
        if self.torn && used > 0 {
            // One byte more than whole records: the batch is not whole records, and a capture refuses it.
            used += 1;
        }
        Ok(used)
    }
}

/// A fake accelerometer with a FIFO, as the bmi088 driver's batches are shaped: one record per
/// sample, stamped from the host's clock, the sample period 5 ms nominal, a tick drain every 365 ms.
/// Its config:
///
/// - `oscillator_ppm`: the chip's rate error, positive when the chip runs fast (default 0).
/// - `stamps = "model"` (default), `"tick"` or `"bind"`: the model from the first sample; the tick-time
///   stamping from before the model (every sample waits for a tick); or the driver from its bind, tick
///   time for `converge_ticks` tick drains (default 16) and the model after (see [`Stamps`]).
/// - `stamp_error_ppm` and `stamp_offset_ms`: a planted rate error and a planted constant offset on the
///   model's stamps (default 0; a check must catch them).
/// - `fault = "tick-backwards"`, `"tick-stale"` or `"model-gap"`: a planted stamp fault (see [`Planted`]).
/// - `torn = true` and `fail = true`: as in [`Fifo`]. For the B8 tool's rehearsal
///   (`testing/crates/bmi088-batch`).
#[driver("fake-fifo-accelerometer", provides = [Accelerometer])]
pub struct FakeFifoAccelerometer {
    fifo: Fifo,
}

impl Lifecycle for FakeFifoAccelerometer {
    type Needs = FakeFifoAccelerometerNeeds;
    const TICKS: bool = true;
    // It has no needs and touches nothing: it may serve a host-owned device.
    const HOST_OWNED: HostOwned = HostOwned::ThroughNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        check_fifo(cfg)
    }

    fn start(_needs: FakeFifoAccelerometerNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            fifo: Fifo::new(cfg, ACCEL_DRAIN_PERIOD_NS, ACCEL_CONVERGE_TICKS),
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(
            Item::value("acceleration.x", ACCEL_READ)
                .unit(Unit::MetrePerSecondSquared, 0)
                .field("x"),
        );
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        self.fifo.tick(now_ns)
    }
}

impl Accelerometer for FakeFifoAccelerometer {
    fn read(&mut self) -> Result<Vector3> {
        Ok(self.fifo.value)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        self.fifo.batch(into, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        self.fifo.batch(into, true)
    }

    /// It takes no calibration.
    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::UNCALIBRATED)
    }
}

/// A fake gyroscope with a FIFO, the same shape as the accelerometer's, with the gyroscope's drain period
/// (250 ms) and, for `stamps = "bind"`, its convergence (64 tick drains by default). The chip takes its
/// samples on its own oscillator (`oscillator_ppm`), stamped on the host's clock. The other settings are
/// the accelerometer's. For the B8 gyroscope rehearsal, and check 7 (the two dies' stamps against each
/// other).
#[driver("fake-fifo-gyroscope", provides = [Gyroscope])]
pub struct FakeFifoGyroscope {
    fifo: Fifo,
}

impl Lifecycle for FakeFifoGyroscope {
    type Needs = FakeFifoGyroscopeNeeds;
    const TICKS: bool = true;
    // It has no needs and touches nothing: it may serve a host-owned device.
    const HOST_OWNED: HostOwned = HostOwned::ThroughNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        check_fifo(cfg)
    }

    fn start(_needs: FakeFifoGyroscopeNeeds, cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            fifo: Fifo::new(cfg, GYRO_DRAIN_PERIOD_NS, GYRO_CONVERGE_TICKS),
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(
            Item::value("angular_rate.x", ACCEL_READ)
                .unit(Unit::RadianPerSecond, 0)
                .field("x"),
        );
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        self.fifo.tick(now_ns)
    }
}

impl Gyroscope for FakeFifoGyroscope {
    fn read(&mut self) -> Result<Vector3> {
        Ok(self.fifo.value)
    }

    fn read_batch(&mut self, into: &mut [u8]) -> Result<usize> {
        self.fifo.batch(into, false)
    }

    fn read_batch_stamped(&mut self, into: &mut [u8]) -> Result<usize> {
        self.fifo.batch(into, true)
    }

    /// It takes no calibration.
    fn calibration(&mut self) -> Result<u32> {
        Ok(lemnos_axis_cal::UNCALIBRATED)
    }
}

/// Duty is per mille, as `fan/1` takes it.
const FAN_MAX: u16 = 1000;
/// The fan contract's `set_duty` (method 1) and `duty` (method 2), and `release` (method 4).
const FAN_SET_DUTY: MethodId = MethodId {
    contract: 0,
    method: 1,
};
const FAN_DUTY: MethodId = MethodId {
    contract: 0,
    method: 2,
};
const FAN_RELEASE: MethodId = MethodId {
    contract: 0,
    method: 4,
};

/// The baselines this process has recorded, by the file that keeps each fan's duty.
static BASELINES: std::sync::Mutex<Vec<(PathBuf, u16)>> = std::sync::Mutex::new(Vec::new());

/// The marker file that makes a fan refuse its writes while it is there: `<file>.refuse`.
fn refusal_marker(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.refuse", path.display()))
}

/// The marker file that makes the fan's drop refuse too while it is there: `<file>.refuse-drop`. With it, the
/// drop's full-duty write is refused as the controller's writes are, which is what the board does.
fn drop_refusal_marker(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.refuse-drop", path.display()))
}

/// The marker file that makes the fan's bind fail while it is there: `<file>.refuse-bind`. A hwmon fan's bind makes
/// no write, so the board's fan is bound again while its writes are still refused; this is for a fan whose bind
/// does fail, which the host then holds out.
fn bind_refusal_marker(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.refuse-bind", path.display()))
}

/// The marker file that makes the fan's reads fail while it is there: `<file>.unreadable`.
fn unreadable_marker(path: &Path) -> PathBuf {
    PathBuf::from(format!("{}.unreadable", path.display()))
}

fn recorded_baseline(path: &Path) -> Option<u16> {
    let records = BASELINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    records
        .iter()
        .find(|(p, _)| p.as_path() == path)
        .map(|(_, base)| *base)
}

fn remember_baseline(path: &Path, base: u16) {
    let mut records = BASELINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    records.retain(|(p, _)| p.as_path() != path);
    records.push((path.to_path_buf(), base));
}

fn forget_baseline(path: &Path) {
    let mut records = BASELINES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    records.retain(|(p, _)| p.as_path() != path);
}

/// A fan on `fan/1` that takes a duty per mille and reports it back, the way `pwm-channel-fan`
/// and `hwmon-fan` do. It starts at its configured `duty`, the duty the fan was at before any driver
/// took it (the baseline of a real hwmon fan, such as pwm1 179 on the B14 board, which is 702 per
/// mille). The first write takes the fan over and records that baseline. `release` puts the fan at
/// full duty, its safe state, as hwmon's and pwm-channel-fan's do; a hand-back puts back the baseline.
/// `file`, when given, keeps the duty in that file as decimal per mille (as a sysfs attribute keeps
/// its value), so a test can read it after the daemon has stopped. A fan that is not taken at drop
/// goes to full duty, as hwmon does. A write is refused with `IO`, as hwmon's write is when the kernel says no. The
/// host counts five `IO`s in a row as a device gone and binds the fan out: its drop leaves full duty on the fan,
/// and a bind takes the fan again. `fail = true` refuses every write; a file named `<file>.refuse` makes the fan
/// refuse its writes while it is there (its drop still lands, unless `<file>.refuse-drop` is there too). A refused write
/// refuses the release and the hand-back as well. It does not refuse the bind: a hwmon fan's bind makes no write,
/// so the host binds the board's fan again about a second after it bound it out, while its writes are still
/// refused, and the fan flaps (bound out, bound again, refused again) for as long as the refusal lasts (B14 check
/// 11, BOARD-4). `<file>.refuse-bind` refuses the bind while it is there, for a fan the host holds out.
/// `<file>.refuse-drop` makes the drop's full-duty write refused as well, as hwmon's is when the kernel refuses
/// the writes: the duty then stays where it was. `<file>.unreadable` makes the duty read fail with `IO` while it is
/// there, which is a fan whose attribute will not read. A read is never refused by `fail` or `<file>.refuse`: a
/// refused fan still reads its duty, as hwmon does. The first write takes the fan over and records its baseline,
/// per file, so a bind after a drop keeps the first baseline.
///
/// `levels`, when given, is the fan's resolution: the number of steps of its full scale, 255 for a hwmon `pwm1`.
/// A duty is then kept as the nearest level and read back from it, with hwmon-fan's rounding
/// (`level = round(duty * levels / 1000)`, `duty = round(level * 1000 / levels)`), so 300 reads back 302 and 900
/// reads back 902, as on the board. The duty item's step is the largest distance between two levels, in per mille,
/// `ceil(1000 / levels)`: 4. Without `levels` the fan keeps any per-mille duty, and its step is 1.
/// `read_offset` is a planted fault: the duty read back is that much above where the fan is.
///
/// For the B14 fan-control rehearsal (`testing/fan-control`) and its daemon tests.
#[driver("fake-fan", provides = [Fan])]
pub struct FakeFan {
    duty: u16,
    /// The duty when the fan was taken over: `None` until the first write.
    baseline: Option<u16>,
    file: Option<PathBuf>,
    fail: bool,
    /// The steps of the fan's full scale, when it has a resolution (`levels`).
    levels: Option<u32>,
    /// A planted error on the duty read back (`read_offset`).
    read_offset: u16,
}

/// The duty a fan of `levels` steps holds for `per_mille`: the nearest level, read back in per mille, with
/// hwmon-fan's rounding both ways.
fn quantised(per_mille: u16, levels: u32) -> u16 {
    let level = (u32::from(per_mille) * levels + 500) / 1000;
    ((level * 1000 + levels / 2) / levels) as u16
}

/// Writes a fake attribute so a reader sees the old value or the new one, never an empty file, as a sysfs attribute
/// reads. The new value is written beside the file and renamed over it: a truncating write would show a reader an
/// empty file between its truncate and its write.
fn write_attribute(path: &Path, text: &str) -> std::io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl FakeFan {
    /// Sets the duty, and the file that keeps it. The file is written first, so a refused write
    /// leaves the duty where it was. A fan with a resolution keeps the nearest level.
    fn put(&mut self, per_mille: u16) -> Result<()> {
        let per_mille = match self.levels {
            Some(levels) => quantised(per_mille, levels),
            None => per_mille,
        };
        if let Some(path) = &self.file {
            write_attribute(path, &format!("{per_mille}\n")).map_err(|_| Status::IO)?;
        }
        self.duty = per_mille;
        Ok(())
    }

    /// The take-over: the first write records the baseline. A fan this process took over before, and let go of
    /// by a drop (which leaves full duty on it), keeps the record of that first take-over, as hwmon does.
    fn take_over(&mut self) {
        if self.baseline.is_some() {
            return;
        }
        let base = match &self.file {
            Some(path) => recorded_baseline(path).unwrap_or(self.duty),
            None => self.duty,
        };
        self.baseline = Some(base);
        if let Some(path) = &self.file {
            remember_baseline(path, base);
        }
    }

    /// Whether this fan refuses writes now: `fail` says so for good, and `<file>.refuse` says so while it
    /// is there.
    fn refusing(&self) -> bool {
        self.fail
            || self
                .file
                .as_ref()
                .is_some_and(|path| refusal_marker(path).exists())
    }

    /// Whether the drop's full-duty write is refused: when the fan refuses everything (`fail`), or while
    /// `<file>.refuse-drop` is there.
    fn refusing_drop(&self) -> bool {
        self.fail
            || self
                .file
                .as_ref()
                .is_some_and(|path| drop_refusal_marker(path).exists())
    }
}

impl FakeFan {
    /// A refused duty write is logged beside the file, with its time in unix milliseconds, so a run can read
    /// the controller's retry schedule (B14 check 11) after the fact. Only the controller's writes are logged,
    /// not the release or hand-back writes.
    fn log_refused(&self) {
        use std::io::Write;
        let Some(path) = &self.file else { return };
        let log = format!("{}.failures", path.display());
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
        {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let _ = writeln!(f, "{ms}");
        }
    }
}

impl Lifecycle for FakeFan {
    type Needs = FakeFanNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[
            Key::optional("duty", Kind::Int),
            Key::optional("fail", Kind::Bool),
            Key::optional("file", Kind::Str),
            Key::optional("levels", Kind::Int),
            Key::optional("read_offset", Kind::Int),
        ])?;
        if let Some(duty) = cfg.int("duty")
            && !(0..=i64::from(FAN_MAX)).contains(&duty)
        {
            return Err(ConfigError::new("duty", "must be 0 to 1000"));
        }
        if let Some(levels) = cfg.int("levels")
            && !(1..=i64::from(FAN_MAX)).contains(&levels)
        {
            return Err(ConfigError::new("levels", "must be 1 to 1000"));
        }
        if let Some(offset) = cfg.int("read_offset")
            && !(0..=i64::from(FAN_MAX)).contains(&offset)
        {
            return Err(ConfigError::new("read_offset", "must be 0 to 1000"));
        }
        Ok(())
    }

    fn start(_needs: FakeFanNeeds, cfg: &Config<'_>) -> Result<Self> {
        let configured = cfg.int("duty").unwrap_or(i64::from(FAN_MAX)) as u16;
        let file = cfg.str("file").map(PathBuf::from);
        // A file that is there holds the fan's duty from before, as a sysfs attribute does.
        let duty = match file.as_ref().map(std::fs::read_to_string) {
            Some(Ok(text)) => text.trim().parse().unwrap_or(configured),
            _ => configured,
        };
        // A bind makes no write to the fan, as hwmon-fan's does not: it binds while the fan's writes are refused.
        // Only `<file>.refuse-bind` refuses it.
        if file
            .as_ref()
            .is_some_and(|path| bind_refusal_marker(path).exists())
        {
            return Err(Status::IO);
        }
        let mut fan = Self {
            duty,
            baseline: None,
            file,
            fail: cfg.bool("fail").unwrap_or(false),
            levels: cfg.int("levels").map(|levels| levels as u32),
            read_offset: cfg.int("read_offset").unwrap_or(0) as u16,
        };
        // The file is the stand-in for the attribute: it is made when it is not there yet, and what it holds is
        // left alone, so the duty the fan had before this bind is the duty it has after it.
        if fan.file.as_ref().is_some_and(|path| !path.exists()) {
            let at = fan.duty;
            fan.put(at)?;
        }
        Ok(fan)
    }

    fn describe(&self, out: &mut Description) {
        // Duty is a count of per mille: exponent 0. The control has its own name, so a `set`
        // finds it and not the read.
        out.add(
            Item::value("duty", FAN_DUTY)
                .unit(Unit::One, 0)
                .range(0, i64::from(FAN_MAX))
                .step(
                    self.levels
                        .map_or(1, |levels| i64::from(1000u32.div_ceil(levels))),
                ),
        );
        out.add(
            Item::control("set_duty", FAN_SET_DUTY)
                .unit(Unit::One, 0)
                .range(0, i64::from(FAN_MAX))
                .step(1),
        );
        out.add(Item::action("release", FAN_RELEASE));
    }
}

impl Fan for FakeFan {
    fn set_duty(&mut self, per_mille: u16) -> Result<()> {
        if per_mille > FAN_MAX {
            return Err(Status::INVALID_ARGUMENT);
        }
        if self.refusing() {
            self.log_refused();
            return Err(Status::IO);
        }
        self.take_over();
        let written = self.put(per_mille);
        if written.is_err() {
            self.log_refused();
        }
        written
    }

    fn duty(&mut self) -> Result<u16> {
        if self
            .file
            .as_ref()
            .is_some_and(|path| unreadable_marker(path).exists())
        {
            return Err(Status::IO);
        }
        Ok(self.duty.saturating_add(self.read_offset).min(FAN_MAX))
    }

    fn rpm(&mut self) -> Result<Option<u32>> {
        // No tachometer on a stand-in.
        Ok(None)
    }

    fn release(&mut self) -> Result<()> {
        if self.refusing() {
            return Err(Status::IO);
        }
        if self.baseline.is_none() {
            return Ok(());
        }
        self.put(FAN_MAX)
    }

    /// A fake has no timer: the timed override is refused by name, as a driver with none would refuse it.
    fn override_for(&mut self, _per_mille: u16, _ms: u32) -> Result<()> {
        Err(Status::NOT_SUPPORTED)
    }

    fn hand_back(&mut self) -> Result<()> {
        if self.refusing() {
            return Err(Status::IO);
        }
        // Nothing taken by this instance, nothing to put back, unless an earlier take-over recorded one: a bind
        // after a drop says what the fan goes back to. The baseline is forgotten once it is back.
        let file_base = self.file.as_deref().and_then(recorded_baseline);
        let Some(baseline) = self.baseline.or(file_base) else {
            return Ok(());
        };
        self.put(baseline)?;
        self.baseline = None;
        if let Some(path) = &self.file {
            forget_baseline(path);
        }
        Ok(())
    }
}

impl Drop for FakeFan {
    fn drop(&mut self) {
        // As hwmon-fan: a fan a driver took and let go of is left at full duty, if the write goes through. A
        // refused write leaves the duty where it was, and nothing can report an error from here.
        if self.baseline.is_some() && !self.refusing_drop() {
            let _ = self.put(FAN_MAX);
        }
    }
}

/// A thermal zone on `temperature/1`, read the way a sysfs zone is: `path` is a directory with a
/// `temp` file in millidegrees Celsius, and each read opens it. A test or a rehearsal sets the
/// temperature by writing that file, and steps it by writing again. A missing file fails the read
/// with `NOT_FOUND`, which is what a missing `thermal_zoneN` gives. `fail = true` fails every read
/// with `IO`, as a zone that will not give a number does.
#[driver("fake-thermal-zone", provides = [Temperature])]
pub struct FakeThermalZone {
    temp: PathBuf,
    fail: bool,
}

/// The temperature attribute's read (`temperature/1`'s `read`, method 1).
const ZONE_READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

impl Lifecycle for FakeThermalZone {
    type Needs = FakeThermalZoneNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[
            Key::required("path", Kind::Str),
            Key::optional("fail", Kind::Bool),
        ])
    }

    fn start(_needs: FakeThermalZoneNeeds, cfg: &Config<'_>) -> Result<Self> {
        let dir = cfg.str("path").ok_or(Status::INVALID_ARGUMENT)?;
        Ok(Self {
            temp: PathBuf::from(dir).join("temp"),
            fail: cfg.bool("fail").unwrap_or(false),
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(Item::value("temperature", ZONE_READ).unit(Unit::DegreeCelsius, 0));
    }
}

impl Temperature for FakeThermalZone {
    fn read(&mut self) -> Result<f32> {
        if self.fail {
            return Err(Status::IO);
        }
        let text = std::fs::read_to_string(&self.temp).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Status::NOT_FOUND,
            std::io::ErrorKind::PermissionDenied => Status::ACCESS,
            _ => Status::IO,
        })?;
        let milli: i32 = text.trim().parse().map_err(|_| Status::IO)?;
        Ok(milli as f32 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::quantised;

    /// The fake fan's resolution is hwmon-fan's: with 255 levels a duty is kept as the nearest level and read
    /// back from it, so 300 reads back 302, 900 reads back 902, and the board's baseline of 702 (pwm1 179) stays.
    /// No duty reads back more than 2 from the one asked for.
    #[test]
    fn a_fan_of_255_levels_reads_back_as_the_boards_pwm1_does() {
        assert_eq!(quantised(300, 255), 302);
        assert_eq!(quantised(900, 255), 902);
        assert_eq!(quantised(702, 255), 702);
        assert_eq!(quantised(450, 255), 451);
        assert_eq!((quantised(0, 255), quantised(1000, 255)), (0, 1000));
        for duty in 0..=1000u16 {
            assert!(quantised(duty, 255).abs_diff(duty) <= 2, "{duty}");
        }
    }
}
