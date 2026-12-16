//! A fan controller: it reads temperatures and drives one fan, as `fan-control/1`. Duty is
//! per-mille, 0 to 1000. Curves, hysteresis, floor and slew are in [`law`].
//!
//! # Wiring
//!
//! The board names the devices it uses, by slot:
//!
//! - `fan` (required): a `fan/1` device, such as `hwmon-fan`.
//! - `t0` (required): a `temperature/1` device.
//! - `t1`, `t2`, `t3` (optional): more temperature devices. Each one named is an input.
//!
//! ```toml
//! [[devices]]
//! id = "fan-control"
//! driver = "fan-control"
//! uses = { fan = "fan", t0 = "cpu-thermal", t1 = "board-thermal" }
//! config = { curve_t0 = "30000:300,60000:600,75000:1000", floor = 300, slew_per_s = 50 }
//! ```
//!
//! # Configuration
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `floor` | 0 | Lowest duty while running (per-mille, 0 to 1000). |
//! | `hysteresis` | 0 | How far an input falls below its peak before its curve lets go (its unit). |
//! | `slew_per_s` | 50 | Most the duty falls per second (per-mille). Rising is immediate. |
//! | `kick_ms` | 0 | From a stopped fan with floor 0: full duty this long first. |
//! | `max_age_ms` | 3000 | How old a reading may be and still count. |
//! | `curve_tN` | 30000:300,60000:600,75000:1000 | Input `tN`'s curve: `value:duty` pairs, values in millidegrees Celsius, ascending. |
//!
//! # Time
//!
//! The driver has no clock of its own. It steps once a second on the host's time, from `tick`:
//! it is called once it starts, when a step or a hold ends, and after every method call, and it
//! returns when it next needs to run. A tick that comes early does nothing. Nothing blocks and no
//! thread sleeps.
//!
//! # Failure
//!
//! - A temperature read that fails keeps the last good reading for `max_age_ms`, then the input is
//!   stale and the fan runs at full duty and the driver reports `Degraded`. A reading comes back
//!   and the curves take over again.
//! - A failed fan write asks the fan for its safe state (`release`, full duty), and the next attempt waits
//!   1 s, then 2 s, 4 s, then 8 s, and stays at 8 s. The controller reports `Degraded` with the attempt count
//!   (`retrying`) meanwhile, and it never gives up.
//! - While the writes are refused the duty item is the fan's read-back. The controller reads the duty once, at the
//!   first failed write of a run of them, and keeps it while the fan is bound in: nothing changes the fan while its
//!   writes are refused, and a read that works resets the host's count of failures in a row, which must reach five
//!   for the host to bind the fan out. Health says whether the safe state is applied (the read-back is full duty)
//!   or not (the fan is at the read-back duty). If the read fails too, the duty is unknown: the duty item is absent,
//!   and health says so.
//! - A call that answers `NO_DEVICE` means the host has bound the fan out (after five refused writes in a row), and
//!   its drop has run. The host answers every call to the fan while it is out, reads included, so the duty cannot be
//!   read: it is unknown, the duty item is absent and `state` fails. The controller keeps the same schedule meanwhile,
//!   and each attempt is a read of the fan. The first read that works means the fan is bound again: the duty it reads
//!   back is the duty the controller reports (full duty if the drop's write landed), and writes resume at the next
//!   step. If the reads still fail but the writes take, control resumes on the writes.
//! - A disabled controller hands the fan back (`hand_back`) to the duty and mode it had before the
//!   controller took it, and makes no writes until it is enabled. A failed hand-back is tried again
//!   each second.
//! - Dropping the driver (the daemon stops, its device stops or is rebound, or a call into it panics)
//!   hands the fan back the same way, unless an input has failed: then it releases the fan to full
//!   duty, since a baseline may be a low fixed duty and nothing knows the board is cool. A killed
//!   process runs no code, so the fan keeps its last duty.
//! - The inputs bind whether or not they run (`#[needs(may_be_down)]`): a sensor that is off or has
//!   failed when the controller binds is a failed input (full duty), never a controller left unbound.
//! - A controller that starts (at boot, or bound again after a rebind) knows nothing of the board:
//!   it starts at full duty and slews down to its curve at `slew_per_s`.
//! - A client's override of the fan lasts until this controller's next step (a second): the controller
//!   writes its duty at every step. If that client goes after a step, the controller is the last writer and
//!   nothing is handed back. If it goes between two steps, the fan goes back to its baseline (the fan
//!   driver's ownership rule, see `hwmon-fan` and `pwm-channel-fan`) for that gap, and the controller takes
//!   the fan again at its next step: about one second, measured.
//!
//! The fan's safe state is full duty, the state a failure leaves it in: the fan driver keeps it
//! (`release`). A controller that is stopped or disabled gives the fan back as it found it, and that is
//! the baseline the fan driver recorded when it took the fan. This controller only decides when it asks
//! for less. Nothing outside the daemon is relied on to cool the board when the daemon's view fails.
//!
//! # State
//!
//! The tuning lives in memory only. A method can change it (`set_settings`, `set_curve`, `hold`,
//! `set_enabled`), and a restart starts again from the board's configuration.

#![no_std]

#[cfg(test)]
extern crate std;

pub mod law;

#[cfg(test)]
mod tests;

use law::{Control, Curve, FULL, SLOTS, parse_curve};
use lemnos_contract_fan::Fan;
use lemnos_contract_fan_control::{FanControl, MAX_POINTS, Point, Settings, State};
use lemnos_contract_temperature::Temperature;
use lemnos_core::{
    Config, ConfigError, ConfigValue, Description, Dev, Health, Item, Key, Kind, Lifecycle,
    MethodId, Result, Retry, Status, Unit, driver,
};

/// The method that reads `State`, for a description.
const STATE: MethodId = MethodId {
    contract: 0,
    method: 1,
};

/// The configuration key of each input's curve.
const CURVE_KEYS: [&str; SLOTS] = ["curve_t0", "curve_t1", "curve_t2", "curve_t3"];

/// Every setting the driver reads from the board file. All are optional: each has a default.
const KEYS: &[Key] = &[
    Key::optional("floor", Kind::Int),
    Key::optional("hysteresis", Kind::Int),
    Key::optional("slew_per_s", Kind::Int),
    Key::optional("kick_ms", Kind::Int),
    Key::optional("max_age_ms", Kind::Int),
    Key::optional("curve_t0", Kind::Str),
    Key::optional("curve_t1", Kind::Str),
    Key::optional("curve_t2", Kind::Str),
    Key::optional("curve_t3", Kind::Str),
];

/// The whole-number settings, each with the range it takes and the reason it is refused.
const RANGES: &[(&str, i64, i64, &str)] = &[
    ("floor", 0, FULL as i64, "must be 0 to 1000"),
    ("hysteresis", 0, i32::MAX as i64, "must be 0 or more"),
    ("slew_per_s", 0, FULL as i64, "must be 0 to 1000"),
    ("kick_ms", 0, u32::MAX as i64, "must be 0 to 4294967295"),
    ("max_age_ms", 1, u32::MAX as i64, "must be 1 to 4294967295"),
];

/// The curve an input gets without its `curve_tN`: 30 °C at 300, 60 °C at 600, 75 °C at full.
const DEFAULT_CURVE: [Point; 3] = [
    Point {
        value: 30_000,
        duty: 300,
    },
    Point {
        value: 60_000,
        duty: 600,
    },
    Point {
        value: 75_000,
        duty: 1000,
    },
];

#[driver("fan-control", provides = [FanControl])]
pub struct FanController {
    #[needs]
    fan: Dev<dyn Fan>,
    // The inputs bind whether or not they run: a sensor that is off or failed at bind is a failed
    // input, which is full duty, rather than a controller that does not bind and leaves the fan
    // where the last one handed it back.
    #[needs(may_be_down)]
    t0: Dev<dyn Temperature>,
    #[needs(optional, may_be_down)]
    t1: Option<Dev<dyn Temperature>>,
    #[needs(optional, may_be_down)]
    t2: Option<Dev<dyn Temperature>>,
    #[needs(optional, may_be_down)]
    t3: Option<Dev<dyn Temperature>>,
    control: Control,
}

impl Lifecycle for FanController {
    type Needs = FanControllerNeeds;
    // Everything this driver does to hardware goes through its needs.
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;

    const TICKS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        for &(key, low, high, reason) in RANGES {
            if let Some(value) = cfg.int(key)
                && !(low..=high).contains(&value)
            {
                return Err(ConfigError::new(key, reason));
            }
        }
        // A curve is checked whether or not its input is wired, so a bad one is refused either way.
        for key in CURVE_KEYS {
            if let Some(ConfigValue::Str(text)) = cfg.get(key)
                && parse_curve(text).is_err()
            {
                return Err(ConfigError::new(
                    key,
                    "must be value:duty pairs, values ascending, duty 0 to 1000",
                ));
            }
        }
        Ok(())
    }

    fn start(needs: FanControllerNeeds, cfg: &Config<'_>) -> Result<Self> {
        let (settings, max_age_ms) = tuning(cfg)?;
        let wired = [
            true,
            needs.t1.is_some(),
            needs.t2.is_some(),
            needs.t3.is_some(),
        ];
        let mut curves = [None; SLOTS];
        for (slot, is_wired) in wired.into_iter().enumerate() {
            if is_wired {
                curves[slot] = Some(curve(cfg, slot)?);
            }
        }
        let control = Control::new(settings, max_age_ms, curves)?;
        let mut fan = needs.fan;
        // A controller starts at full duty and slews down to its curve. The write is made here, not at the
        // first tick: a controller stopped and started again has just handed the fan back to its baseline,
        // which may be below the curve. A refused write is the first tick's to handle, as any other.
        let _ = u16::try_from(law::FULL).map(|full| fan.set_duty(full));
        Ok(Self {
            fan,
            t0: needs.t0,
            t1: needs.t1,
            t2: needs.t2,
            t3: needs.t3,
            control,
        })
    }

    fn describe(&self, out: &mut Description) {
        // Per mille, from 0 to FULL, as the law's duty and demand are: a count, exponent 0. Absent while the
        // fan's duty is unknown (its writes are refused and its reads fail, or the host has it bound out).
        if self.control.duty_known().is_some() {
            out.add(
                Item::value("duty", STATE)
                    .unit(Unit::One, 0)
                    .field("duty")
                    .range(0, i64::from(law::FULL))
                    .step(1),
            );
        }
        out.add(
            Item::value("demand", STATE)
                .unit(Unit::One, 0)
                .field("demand")
                .range(0, i64::from(law::FULL))
                .step(1),
        );
    }

    fn health(&self) -> Health {
        self.control.health()
    }

    fn retrying(&self) -> Option<Retry> {
        self.control
            .retry()
            .map(|(attempts, next_ns, bound_out)| Retry {
                attempts,
                next_ns,
                reason: if bound_out {
                    law::BOUND_OUT
                } else {
                    law::WRITE_FAILED
                },
            })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        self.control.begin(now_ns);
        if self.control.release_due(now_ns) {
            self.hand_back_fan(now_ns);
        }
        if self.control.step_due(now_ns) {
            for slot in 0..SLOTS {
                if self.control.present(slot) {
                    let reading = self.read(slot).and_then(millidegrees);
                    self.control.observe(slot, reading, now_ns);
                }
            }
            if let Some(duty) = self.control.step(now_ns) {
                self.attempt(duty, now_ns);
            }
        }
        self.control.next_due()
    }
}

impl FanController {
    /// Reads input `slot`, if a device is wired to it.
    fn read(&mut self, slot: usize) -> Option<f32> {
        match slot {
            0 => self.t0.read().ok(),
            1 => self.t1.as_mut()?.read().ok(),
            2 => self.t2.as_mut()?.read().ok(),
            3 => self.t3.as_mut()?.read().ok(),
            _ => None,
        }
    }

    /// One attempt at the fan, which the control law has said is due.
    fn attempt(&mut self, duty: i32, now_ns: u64) {
        // The host has the fan bound out, and answers the duty read the same way it answers a write. The attempt is
        // a read: when it works the fan is bound again, and what it reads back is the duty it is at.
        if self.control.is_bound_out() {
            match self.fan.duty() {
                Ok(read) => {
                    self.control.rebound(i32::from(read));
                    return;
                }
                Err(status) if status == Status::NO_DEVICE => {
                    self.control.write_failed(now_ns, true);
                    return;
                }
                // Bound in, but its duty will not read: the write below says whether the fan takes it.
                Err(_) => {}
            }
        }
        let written = u16::try_from(duty)
            .map_err(|_| Status::INVALID_ARGUMENT)
            .and_then(|per_mille| self.fan.set_duty(per_mille));
        match written {
            Ok(()) => self.control.wrote(),
            Err(status) => {
                // The safe state for a failure: full duty. A refused release leaves the fan where it is, and the
                // read below says where that is.
                let released = self.fan.release();
                // NO_DEVICE from the write or from the release: the host has bound the fan out (after refused
                // writes, five in a row), and the drop ran with it. The attempts go on until the fan is bound
                // again, and the duty is unknown meanwhile. The release answers NO_DEVICE in the same attempt when
                // the fifth refusal was the write, so the controller learns of the bind-out at once.
                let out = status == Status::NO_DEVICE || released.err() == Some(Status::NO_DEVICE);
                self.control.write_failed(now_ns, out);
                if self.control.wants_readback() {
                    self.control.read_back(self.fan.duty().ok().map(i32::from));
                }
            }
        }
    }

    /// Hands the fan back to the state it had before this controller took it. If that fails, the
    /// control law tries again in a second.
    fn hand_back_fan(&mut self, now_ns: u64) {
        match self.fan.hand_back() {
            Ok(()) => self.control.released(),
            Err(_) => self.control.release_failed(now_ns),
        }
    }
}

impl Drop for FanController {
    fn drop(&mut self) {
        // Stopping hands the fan back to its baseline, unless an input has failed: then nothing
        // knows the board is cool, and the fan is released to full duty, its safe state (a
        // baseline may be a low fixed duty). Nothing can report an error from here: a hand-back
        // that fails leaves the fan's own drop to put it at full duty.
        if self.control.inputs_failed() {
            let _ = self.fan.release();
        } else {
            let _ = self.fan.hand_back();
        }
    }
}

impl FanControl for FanController {
    fn state(&mut self) -> Result<State> {
        // While the fan's duty is unknown there is no state to give: the duty item is absent the same way.
        self.control.state().ok_or(Status::NOT_FOUND)
    }

    fn settings(&mut self) -> Result<Settings> {
        Ok(self.control.settings())
    }

    fn set_settings(&mut self, settings: Settings) -> Result<()> {
        self.control.set_settings(settings)
    }

    fn curve(&mut self, input: u8, into: &mut [u8]) -> Result<usize> {
        let curve = self.control.curve(input)?;
        Point::write_all(curve.points(), into)
    }

    fn set_curve(&mut self, input: u8, points: &[u8]) -> Result<()> {
        let mut buf = [Point::default(); MAX_POINTS];
        let mut count = 0;
        for point in Point::read_all(points)? {
            let slot = buf.get_mut(count).ok_or(Status::INVALID_ARGUMENT)?;
            *slot = point;
            count += 1;
        }
        self.control.set_curve(input, &buf[..count])
    }

    fn hold(&mut self, duty: i32, ms: u32) -> Result<()> {
        self.control.hold(duty, ms)
    }

    fn release_hold(&mut self) -> Result<()> {
        self.control.release_hold();
        Ok(())
    }

    fn set_enabled(&mut self, enabled: bool) -> Result<()> {
        self.control.set_enabled(enabled);
        Ok(())
    }
}

/// Degrees Celsius as millidegrees, rounded. A value that is not a finite number in a sane
/// range is no reading at all.
fn millidegrees(celsius: f32) -> Option<i32> {
    let milli = celsius * 1000.0;
    if !milli.is_finite() || !(-1.0e9..=1.0e9).contains(&milli) {
        return None;
    }
    Some(if milli >= 0.0 {
        (milli + 0.5) as i32
    } else {
        (milli - 0.5) as i32
    })
}

/// A whole-number setting, or `default` when it is not set. Its range is checked by
/// `check_config`.
fn int(cfg: &Config<'_>, key: &str, default: i64) -> Result<i64> {
    match cfg.get(key) {
        None => Ok(default),
        Some(ConfigValue::Int(value)) => Ok(value),
        Some(_) => Err(Status::INVALID_ARGUMENT),
    }
}

/// The tuning and the staleness limit, from the configuration.
fn tuning(cfg: &Config<'_>) -> Result<(Settings, u32)> {
    let settings = Settings {
        floor: int(cfg, "floor", 0)? as i32,
        hysteresis: int(cfg, "hysteresis", 0)? as i32,
        slew_per_s: int(cfg, "slew_per_s", 50)? as i32,
        kick_ms: int(cfg, "kick_ms", 0)? as u32,
    };
    let max_age_ms = int(cfg, "max_age_ms", 3000)? as u32;
    Ok((settings, max_age_ms))
}

/// Input `slot`'s curve from its `curve_tN`, or the default.
fn curve(cfg: &Config<'_>, slot: usize) -> Result<Curve> {
    match cfg.get(CURVE_KEYS[slot]) {
        None => Curve::new(&DEFAULT_CURVE),
        Some(ConfigValue::Str(text)) => parse_curve(text),
        Some(_) => Err(Status::INVALID_ARGUMENT),
    }
}
