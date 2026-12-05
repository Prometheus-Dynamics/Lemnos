#[cfg(test)]
#[path = "tests.rs"]
mod tests;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::pattern::{self, Pattern, advance, draw, next_change};
use lemnos_contract_indicator::{
    FULL_PROGRESS, Indicator as IndicatorContract, MAX_CEILINGS, MAX_LOCATE_SECONDS, NO_PROGRESS,
    STATES,
};
use lemnos_contract_pixels::{MAX_LOCAL_LEDS, Pixels};
use lemnos_contract_self_test::{
    Bench, Flow, Measure, Record, Runner, Scratch, SelfTest, Spec, reason,
};
use lemnos_core::describe::SliceSink;
use lemnos_core::{
    CallerId, Config, ConfigError, ConfigValue, Description, Dev, Health, Item, JobId, JobState,
    Key, Kind, Lifecycle, MethodId, Reply, Result, Status, driver,
};

/// `self-test/1`'s `run`, the second contract the driver serves.
const RUN: MethodId = MethodId {
    contract: 1,
    method: 2,
};
/// The checks this driver offers. Its names are stable.
const SPECS: &[Spec] = &[Spec {
    name: "lamp",
    description: "the indicator shows the receiving state for two seconds",
    intrusive: true,
    operator: true,
    fixture: "an operator watching the indicator",
    expect_ms: 2000,
}];
/// `indicator/1`'s `locating`, the reading that says locate is showing.
const LOCATING: MethodId = MethodId {
    contract: 0,
    method: 4,
};
/// `indicator/1` readback methods (`#[added]`): live active layer, state, pattern, brightness,
/// progress, and per-LED RGBW frame.
const LAYER: MethodId = MethodId {
    contract: 0,
    method: 6,
};
const STATE: MethodId = MethodId {
    contract: 0,
    method: 7,
};
const PATTERN: MethodId = MethodId {
    contract: 0,
    method: 8,
};
const BRIGHTNESS: MethodId = MethodId {
    contract: 0,
    method: 9,
};
const PROGRESS: MethodId = MethodId {
    contract: 0,
    method: 10,
};
const FRAME: MethodId = MethodId {
    contract: 0,
    method: 11,
};
/// `indicator/1`'s `ceiling` and `ceiling_holder` (`#[added]`): the ceiling in force and who holds it.
const CEILING: MethodId = MethodId {
    contract: 0,
    method: 14,
};
const CEILING_HOLDER: MethodId = MethodId {
    contract: 0,
    method: 15,
};
/// `pixels/1`'s `pixel_count`, the third contract the driver serves.
const PIXEL_COUNT: MethodId = MethodId {
    contract: 2,
    method: 1,
};
/// The state the `lamp` test shows.
const LAMP_STATE: &str = "receiving";
/// `idle`, `done` and `link_lost` in [`STATES`].
const IDLE: usize = 0;
const DONE: usize = 4;
const LINK_LOST: usize = 10;
/// The working states in [`STATES`]: shown while a job is under way. When the caller that set one
/// goes, the indicator shows `link_lost` (see [`lemnos_contract_indicator`]). The rest are end
/// states, and stay.
const WORKING: [usize; 7] = [1, 2, 3, 6, 7, 8, 9];
/// What locate shows unless the board says.
const LOCATE_DEFAULT: &str = "blink #ffffff period=250";
/// How long `done` shows unless the board says, and the most it may say, in milliseconds.
const DONE_MS_DEFAULT: i64 = 5_000;
const DONE_MS_MAX: i64 = 60_000;
const NS_PER_S: u64 = 1_000_000_000;

/// The layer on top: what the LEDs show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Top {
    Idle,
    App,
    State(usize),
    Lamp,
    Locate,
}
/// How long the `lamp` test holds its state.
const LAMP_NS: u64 = 2_000 * NS_PER_MS;

const NS_PER_MS: u64 = 1_000_000;
/// The first retry after a failed write, and the longest one.
const BACKOFF_FIRST_NS: u64 = 100 * NS_PER_MS;
const BACKOFF_MAX_NS: u64 = 8_000 * NS_PER_MS;

/// An indicator on a `pixels/1` device.
#[driver("indicator", provides = [IndicatorContract, SelfTest, Pixels])]
pub struct Indicator {
    #[needs]
    pixels: Dev<dyn Pixels>,
    count: usize,
    /// One pattern per state, in [`STATES`]'s order.
    patterns: Vec<Pattern>,
    /// What locate shows.
    locate_pattern: Pattern,
    /// How long `done` shows.
    done_ns: u64,
    /// The state set through `indicator/1` ([`IDLE`] when none shows).
    state: usize,
    progress: u16,
    /// A method set the state since the last tick.
    changed: bool,
    /// A method set a different state since the last tick: its pattern starts from the beginning.
    /// The same state set again (a new progress) carries on where it is.
    restart: bool,
    /// Who set the state.
    state_owner: CallerId,
    /// How far the shown pattern's breath has gone (see [`pattern::advance`]), and when it was
    /// last moved on.
    phase: u32,
    phase_at_ns: u64,
    /// When the state was set.
    state_at_ns: u64,
    /// The application's frame as its `set` calls leave it, and as its last `show` took it.
    app: Vec<u8>,
    app_shown: Vec<u8>,
    /// Who drives the application layer, once someone has.
    app_owner: Option<CallerId>,
    /// The owner has shown a frame: the layer is there.
    app_live: bool,
    /// A frame was shown since the last tick.
    app_dirty: bool,
    /// The `lamp` test is showing its state.
    lamp: bool,
    /// A `locate` asked since the last tick, in seconds (0 ends it), and who asked.
    locate_asked: Option<u16>,
    locate_owner: CallerId,
    /// When the locate that is showing ends.
    locate_until: Option<u64>,
    /// The layer the frame was last drawn for, and when it came on top.
    top: Top,
    since_ns: u64,
    /// The frame for the current state, 4 bytes per LED.
    frame: Vec<u8>,
    /// When the frame next changes (`None` while it doesn't).
    render_at: Option<u64>,
    /// The frame has not reached the device.
    unsent: bool,
    /// When an unsent frame is next tried.
    retry_at: u64,
    /// The current retry interval after a failure (0 when the last write succeeded).
    backoff: u64,
    /// The last write failed.
    failed: bool,
    /// The board's ceiling, from its config: it always holds.
    board_ceiling: Option<u8>,
    /// The callers' ceilings, in the order they were first held. Room for [`MAX_CEILINGS`] is
    /// taken at start, so holding one allocates nothing.
    ceilings: Vec<(CallerId, u8)>,
    /// A ceiling was held, changed or given up since the last tick: the frame goes out again.
    recap: bool,
    /// The self-test checks: their runs and the last result of each.
    runner: Runner,
    /// Who the method being run is for (see [`Lifecycle::caller`]).
    calling: CallerId,
}

impl Indicator {
    /// Sends the frame to the device, in chunks of at most [`MAX_LOCAL_LEDS`], with the ceiling in
    /// force applied, then shows it.
    fn write(&mut self) -> Result<()> {
        let mut bytes = [0u8; 4 * MAX_LOCAL_LEDS];
        let ceiling = self.ceiling_in_force().map(|(level, _)| level);
        for (chunk, leds) in self.frame.chunks(4 * MAX_LOCAL_LEDS).enumerate() {
            bytes[..leds.len()].copy_from_slice(leds);
            if let Some(level) = ceiling {
                cap(&mut bytes[..leds.len()], level);
            }
            // Each chunk starts at an LED index below the strip's count, which fits in u16.
            let offset = (chunk * MAX_LOCAL_LEDS) as u16;
            self.pixels.set(offset, &bytes[..leds.len()])?;
        }
        self.pixels.show()
    }
}

/// The name of a configured state, `state.<name>`.
fn key(state: &str) -> String {
    let mut key = String::from("state.");
    key.push_str(state);
    key
}

/// The settings this driver reads from its board file config.
const KEYS: &[Key] = &[
    Key::optional("brightness", Kind::Int),
    Key::optional("ceiling", Kind::Int),
    Key::optional("locate", Kind::Str),
    Key::optional("done_ms", Kind::Int),
    Key::optional("state.idle", Kind::Str),
    Key::optional("state.receiving", Kind::Str),
    Key::optional("state.writing", Kind::Str),
    Key::optional("state.verifying", Kind::Str),
    Key::optional("state.done", Kind::Str),
    Key::optional("state.failed", Kind::Str),
    Key::optional("state.waiting", Kind::Str),
    Key::optional("state.connected", Kind::Str),
    Key::optional("state.backing_up", Kind::Str),
    Key::optional("state.erasing", Kind::Str),
    Key::optional("state.link_lost", Kind::Str),
    Key::optional("state.write_failed", Kind::Str),
    Key::optional("state.verify_mismatch", Kind::Str),
    Key::optional("state.image_refused", Kind::Str),
];

impl Lifecycle for Indicator {
    type Needs = IndicatorNeeds;
    // Everything this driver does to hardware goes through its needs.
    const HOST_OWNED: lemnos_core::HostOwned = lemnos_core::HostOwned::ThroughNeeds;
    /// Ticked: a blink or chase, the write retries, and the self-test's steps are the timed work.
    const TICKS: bool = true;
    // The self-test runs its steps from the tick, and tracks who sets the state.
    const JOBS: bool = true;
    const TRACKS_CALLERS: bool = true;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        if let Some(level) = cfg.int("brightness")
            && u8::try_from(level).is_err()
        {
            return Err(ConfigError::new("brightness", "must be 0 to 255"));
        }
        if let Some(level) = cfg.int("ceiling")
            && u8::try_from(level).is_err()
        {
            return Err(ConfigError::new("ceiling", "must be 0 (dark) to 255"));
        }
        if let Some(ms) = cfg.int("done_ms")
            && !(0..=DONE_MS_MAX).contains(&ms)
        {
            return Err(ConfigError::new(
                "done_ms",
                "must be 0 (done stays) to 60000",
            ));
        }
        if let Some(text) = cfg.str("locate")
            && let Err(refused) = pattern::parse(text, 255)
        {
            return Err(ConfigError::new("locate", refused.0));
        }
        // Each state's pattern text must parse. The brightness it falls back to does not change
        // whether it parses, so any value will do here.
        for &(name, value) in cfg.entries() {
            if let ConfigValue::Str(text) = value
                && name.starts_with("state.")
                && let Err(refused) = pattern::parse(text, 255)
            {
                return Err(ConfigError::new(name, refused.0));
            }
        }
        Ok(())
    }

    fn start(mut needs: IndicatorNeeds, cfg: &Config<'_>) -> Result<Self> {
        let count = usize::from(needs.pixels.pixel_count()?);
        let brightness = match cfg.int("brightness") {
            // The range is checked by check_config.
            Some(level) => u8::try_from(level).map_err(|_| Status::INVALID_ARGUMENT)?,
            None => 255,
        };
        let defaults = pattern::defaults();
        let mut patterns = Vec::with_capacity(STATES.len());
        for (name, default) in STATES.iter().zip(defaults) {
            let text = cfg.str(&key(name)).unwrap_or(default);
            // The text is checked by check_config; this builds the pattern from it.
            let parsed = pattern::parse(text, brightness).map_err(|_| Status::INVALID_ARGUMENT)?;
            patterns.push(parsed);
        }
        let locate_pattern =
            pattern::parse(cfg.str("locate").unwrap_or(LOCATE_DEFAULT), brightness)
                .map_err(|_| Status::INVALID_ARGUMENT)?;
        // The range is checked by check_config.
        let done_ms = u64::try_from(cfg.int("done_ms").unwrap_or(DONE_MS_DEFAULT))
            .map_err(|_| Status::INVALID_ARGUMENT)?;
        // The range is checked by check_config.
        let board_ceiling = cfg
            .int("ceiling")
            .map(|level| u8::try_from(level).map_err(|_| Status::INVALID_ARGUMENT))
            .transpose()?;
        Ok(Self {
            pixels: needs.pixels,
            count,
            patterns,
            locate_pattern,
            done_ns: done_ms * NS_PER_MS,
            state: IDLE,
            progress: NO_PROGRESS,
            // The first tick draws idle, so the strip is never left as it was found.
            changed: true,
            restart: true,
            state_owner: CallerId::LOCAL,
            phase: 0,
            phase_at_ns: 0,
            state_at_ns: 0,
            app: alloc::vec![0; count * 4],
            app_shown: alloc::vec![0; count * 4],
            app_owner: None,
            app_live: false,
            app_dirty: false,
            lamp: false,
            locate_asked: None,
            locate_owner: CallerId::LOCAL,
            locate_until: None,
            top: Top::Idle,
            since_ns: 0,
            frame: alloc::vec![0; count * 4],
            // Drawn at the first tick, whatever is on top then.
            render_at: Some(0),
            unsent: false,
            retry_at: 0,
            backoff: 0,
            failed: false,
            board_ceiling,
            ceilings: Vec::with_capacity(MAX_CEILINGS),
            recap: false,
            runner: Runner::new(SPECS),
            calling: CallerId::LOCAL,
        })
    }

    fn describe(&self, out: &mut Description) {
        out.add(Item::action("self_test", RUN));
        out.add(Item::value("locating", LOCATING).dimensionless());
        out.add(Item::value("layer", LAYER).dimensionless());
        out.add(Item::value("state", STATE).dimensionless());
        out.add(Item::value("pattern", PATTERN).dimensionless());
        out.add(
            Item::value("brightness", BRIGHTNESS)
                .dimensionless()
                .range(0, 255),
        );
        out.add(
            Item::value("progress", PROGRESS)
                .dimensionless()
                .range(0, i64::from(FULL_PROGRESS)),
        );
        out.add(Item::value("pixel_count", PIXEL_COUNT).dimensionless());
        out.add(Item::value("frame", FRAME).dimensionless());
        out.add(
            Item::value("ceiling", CEILING)
                .dimensionless()
                .range(0, 255),
        );
        out.add(Item::value("ceiling_holder", CEILING_HOLDER).dimensionless());
    }

    fn health(&self) -> Health {
        if self.failed {
            return Health::Failed("the last write to the pixels failed; retrying");
        }
        if let Some(why) = self.runner.health() {
            return Health::Degraded(why);
        }
        Health::Ok
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        // The test's steps first, so the frame they set is drawn in this same tick.
        let test = {
            let mut bench = Lamp {
                lamp: &mut self.lamp,
            };
            self.runner.tick(now_ns, &mut bench)
        };
        let frame = self.tick_frame(now_ns);
        match (test, frame) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn caller(&mut self, caller: CallerId) {
        self.calling = caller;
        self.runner.caller(caller);
    }

    fn caller_gone(&mut self, caller: CallerId) {
        self.runner.caller_gone(caller);
        // So does its ceiling: the next lowest is in force.
        self.drop_ceiling(caller);
        // The application's layer goes with its owner, and what is under it shows.
        if self.app_owner == Some(caller) {
            self.drop_app();
        }
        // A working state set by the caller that went shows that its link was lost.
        if self.state_owner == caller && WORKING.contains(&self.state) {
            self.state = LINK_LOST;
            self.progress = NO_PROGRESS;
            self.state_owner = CallerId::LOCAL;
            self.changed = true;
            self.restart = true;
        }
        // So does a locate with the caller that asked for it.
        if self.locate_owner == caller
            && (self.locate_until.is_some() || self.locate_asked.is_some())
        {
            self.locate_asked = Some(0);
        }
    }

    fn job(&mut self, job: JobId, result: &mut Reply<'_>) -> JobState {
        self.runner.job(job, result)
    }

    fn job_cancel(&mut self, job: JobId) {
        let mut bench = Lamp {
            lamp: &mut self.lamp,
        };
        self.runner.cancel(job, &mut bench);
    }
}

impl SelfTest for Indicator {
    fn tests(&mut self, into: &mut [u8]) -> Result<usize> {
        self.runner.write_tests(into)
    }

    fn run(&mut self, name: &str, confirmed: bool) -> Result<JobId> {
        self.runner.start(name, confirmed, self.calling)
    }

    fn last(&mut self, into: &mut [u8]) -> Result<usize> {
        self.runner.write_last(into)
    }
}

/// The `lamp` test's steps: it shows [`LAMP_STATE`] for [`LAMP_NS`] as a layer of its own, over the
/// state and the application, and then is gone: what was under it shows again as it now stands.
struct Lamp<'a> {
    lamp: &'a mut bool,
}

impl Bench for Lamp<'_> {
    fn step(&mut self, _test: usize, now_ns: u64, scratch: &mut Scratch) -> Flow {
        if scratch.step == 0 {
            scratch.step = 1;
            *self.lamp = true;
            return Flow::Wait(now_ns + LAMP_NS);
        }
        Flow::Done(
            Record::pass(reason::OPERATOR_CONFIRMED)
                .said("an operator confirmed the indicator showed the state")
                .measure(Measure::new("held", (LAMP_NS / NS_PER_MS) as i64, 0, "ms")),
        )
    }

    fn restore(&mut self, _scratch: &mut Scratch) -> core::result::Result<(), Status> {
        *self.lamp = false;
        Ok(())
    }
}

impl Indicator {
    /// The layer on top as things stand (reflecting a pending `locate` request even before the
    /// next tick runs).
    fn active_top(&self) -> Top {
        let locating = match self.locate_asked {
            Some(seconds) => seconds != 0,
            None => self.locate_until.is_some(),
        };
        if locating {
            Top::Locate
        } else if self.lamp {
            Top::Lamp
        } else if self.state != IDLE {
            Top::State(self.state)
        } else if self.app_live {
            Top::App
        } else {
            Top::Idle
        }
    }

    /// The layer on top as things stand.
    fn top(&self) -> Top {
        if self.locate_until.is_some() {
            Top::Locate
        } else if self.lamp {
            Top::Lamp
        } else if self.state != IDLE {
            Top::State(self.state)
        } else if self.app_live {
            Top::App
        } else {
            Top::Idle
        }
    }

    /// The pattern a layer draws, and its progress. `None` for the application's layer, whose
    /// frame is its own.
    fn pattern_of(&self, top: Top) -> Option<(Pattern, Option<u16>)> {
        let lamp = || {
            STATES
                .iter()
                .position(|name| *name == LAMP_STATE)
                .unwrap_or(IDLE)
        };
        match top {
            Top::App => None,
            Top::Idle => Some((self.patterns[IDLE], None)),
            Top::State(state) => Some((
                self.patterns[state],
                (self.progress != NO_PROGRESS).then_some(self.progress),
            )),
            Top::Lamp => Some((self.patterns[lamp()], None)),
            Top::Locate => Some((self.locate_pattern, None)),
        }
    }

    /// Takes what the methods asked since the last tick, ends what has run its time, draws the top
    /// layer's frame when it is due, and sends it.
    fn tick_frame(&mut self, now_ns: u64) -> Option<u64> {
        let set = core::mem::take(&mut self.changed);
        let restart = core::mem::take(&mut self.restart);
        if set {
            self.state_at_ns = now_ns;
        }
        // `done` is not a lasting layer: after its time whatever is under it shows. A time of 0
        // keeps it until another state is set.
        let done_at = (self.state == DONE && self.done_ns > 0)
            .then(|| self.state_at_ns.saturating_add(self.done_ns));
        if done_at.is_some_and(|at| now_ns >= at) {
            self.state = IDLE;
            self.progress = NO_PROGRESS;
        }
        let done_at = done_at.filter(|_| self.state == DONE);
        if let Some(seconds) = self.locate_asked.take() {
            self.locate_until =
                (seconds != 0).then(|| now_ns.saturating_add(u64::from(seconds) * NS_PER_S));
        }
        if self.locate_until.is_some_and(|until| now_ns >= until) {
            self.locate_until = None;
        }
        let shown = core::mem::take(&mut self.app_dirty);

        let top = self.top();
        // A layer that came on top starts its pattern from the beginning. So does a different
        // state set while it is on top; the same state set again (a new progress) is drawn again
        // where its pattern is, so a breath carries on at its new pace. An application's new
        // frame is drawn when it is on top. What happens under the top layer changes nothing that
        // is shown.
        if top != self.top || (restart && matches!(top, Top::State(_))) {
            self.top = top;
            self.since_ns = now_ns;
            self.phase = 0;
            self.phase_at_ns = now_ns;
            self.render_at = Some(now_ns);
        } else if (set && matches!(top, Top::State(_))) || (shown && top == Top::App) {
            self.render_at = Some(now_ns);
        }
        if let Some(at) = self.render_at
            && now_ns >= at
        {
            match self.pattern_of(top) {
                Some((pattern, progress)) => {
                    let elapsed_ms = now_ns.saturating_sub(self.since_ns) / NS_PER_MS;
                    if let Some(breath) = pattern.breath() {
                        self.phase = advance(
                            self.phase,
                            now_ns.saturating_sub(self.phase_at_ns),
                            breath.period_at(progress),
                        );
                    }
                    self.phase_at_ns = now_ns;
                    draw(
                        &pattern,
                        self.count,
                        progress,
                        elapsed_ms,
                        self.phase,
                        &mut self.frame,
                    );
                    self.render_at = next_change(&pattern, self.count, elapsed_ms)
                        .map(|ms| self.since_ns + ms * NS_PER_MS);
                }
                None => {
                    self.frame.copy_from_slice(&self.app_shown);
                    self.render_at = None;
                }
            }
            self.unsent = true;
            self.retry_at = now_ns;
        }
        // A new ceiling sends the frame again. A frame already waiting goes out with it when its
        // retry comes; a failing write is not tried sooner for it.
        if core::mem::take(&mut self.recap) && !self.unsent {
            self.unsent = true;
            self.retry_at = now_ns;
        }
        if self.unsent && now_ns >= self.retry_at {
            match self.write() {
                Ok(()) => {
                    self.unsent = false;
                    self.failed = false;
                    self.backoff = 0;
                }
                Err(_) => {
                    self.failed = true;
                    self.backoff = if self.backoff == 0 {
                        BACKOFF_FIRST_NS
                    } else {
                        (self.backoff * 2).min(BACKOFF_MAX_NS)
                    };
                    self.retry_at = now_ns + self.backoff;
                }
            }
        }
        // The next thing with a time: a frame change, a retry, `done` dropping, locate ending.
        [
            self.render_at,
            self.unsent.then_some(self.retry_at),
            done_at,
            self.locate_until,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The application's layer is gone: no owner, no frame. What is under it shows at the next
    /// tick, and nothing of the last owner's frame is left for the next.
    fn drop_app(&mut self) {
        self.app_owner = None;
        self.app_live = false;
        self.app.fill(0);
        self.app_shown.fill(0);
    }

    /// The ceiling in force and who holds it: the lowest held, the board's first on a tie, then the
    /// earliest caller's. `None` when no one holds one.
    fn ceiling_in_force(&self) -> Option<(u8, Holder)> {
        let board = self.board_ceiling.map(|level| (level, Holder::Board));
        self.ceilings
            .iter()
            .map(|&(caller, level)| (level, Holder::Caller(caller)))
            .fold(board, |low, held| match low {
                Some(low) if low.0 <= held.0 => Some(low),
                _ => Some(held),
            })
    }

    /// `caller`'s ceiling goes, if it holds one.
    fn drop_ceiling(&mut self, caller: CallerId) {
        if let Some(at) = self.ceilings.iter().position(|&(c, _)| c == caller) {
            self.ceilings.remove(at);
            self.recap = true;
        }
    }

    /// Whether the method being run may drive the application's layer: its owner, or the first
    /// caller to try while it has none.
    fn app_caller(&mut self) -> Result<()> {
        match self.app_owner {
            Some(owner) if owner != self.calling => Err(Status::BUSY),
            Some(_) => Ok(()),
            None => {
                self.app_owner = Some(self.calling);
                Ok(())
            }
        }
    }
}

/// The application's layer: the indicator as a strip. See the crate notes.
impl Pixels for Indicator {
    fn pixel_count(&mut self) -> Result<u16> {
        u16::try_from(self.count).map_err(|_| Status::IO)
    }

    fn set(&mut self, offset: u16, pixels: &[u8]) -> Result<()> {
        self.app_caller()?;
        let at = usize::from(offset) * 4;
        // LEDs past the end are ignored, and a partial LED at the end is dropped, as a strip does.
        let room = self.app.len().saturating_sub(at);
        let len = (pixels.len() / 4 * 4).min(room);
        if len > 0 {
            self.app[at..at + len].copy_from_slice(&pixels[..len]);
        }
        Ok(())
    }

    fn show(&mut self) -> Result<()> {
        self.app_caller()?;
        // The frame is taken whole here: what is shown never has half of a later one in it.
        self.app_shown.copy_from_slice(&self.app);
        self.app_live = true;
        self.app_dirty = true;
        Ok(())
    }
}

impl IndicatorContract for Indicator {
    fn set(&mut self, state: &str, progress: u16) -> Result<()> {
        let index = STATES
            .iter()
            .position(|name| *name == state)
            .ok_or(Status::INVALID_ARGUMENT)?;
        if progress != NO_PROGRESS && progress > FULL_PROGRESS {
            return Err(Status::INVALID_ARGUMENT);
        }
        // Taken whatever is on top: under a locate or the lamp test it shows when they end.
        self.restart |= index != self.state;
        self.state = index;
        self.progress = progress;
        self.state_owner = self.calling;
        self.changed = true;
        Ok(())
    }

    fn locate(&mut self, seconds: u16) -> Result<()> {
        if seconds > MAX_LOCATE_SECONDS {
            return Err(Status::INVALID_ARGUMENT);
        }
        // The lamp test is an operator watching the LEDs for what it shows.
        if seconds != 0 && self.runner.busy() {
            return Err(Status::BUSY);
        }
        self.locate_asked = Some(seconds);
        self.locate_owner = self.calling;
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        match self.app_owner {
            Some(owner) if owner != self.calling => Err(Status::BUSY),
            Some(_) => {
                self.drop_app();
                Ok(())
            }
            None => Ok(()),
        }
    }

    fn locating(&mut self) -> Result<bool> {
        Ok(match self.locate_asked {
            Some(seconds) => seconds != 0,
            None => self.locate_until.is_some(),
        })
    }

    fn states(&mut self, into: &mut [u8]) -> Result<usize> {
        let mut text = String::new();
        for (i, name) in STATES.iter().enumerate() {
            if i > 0 {
                text.push(',');
            }
            text.push_str(name);
        }
        let bytes = text.as_bytes();
        let slot = into
            .get_mut(..bytes.len())
            .ok_or(Status::BUFFER_TOO_SMALL)?;
        slot.copy_from_slice(bytes);
        Ok(bytes.len())
    }

    fn layer(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = match self.active_top() {
            Top::Idle => "idle",
            Top::App => "app",
            Top::State(_) => "state",
            Top::Lamp => "lamp",
            Top::Locate => "locate",
        };
        copy_bytes(name.as_bytes(), into)
    }

    fn state(&mut self, into: &mut [u8]) -> Result<usize> {
        let name = STATES.get(self.state).copied().unwrap_or(STATES[IDLE]);
        copy_bytes(name.as_bytes(), into)
    }

    fn pattern(&mut self, into: &mut [u8]) -> Result<usize> {
        match self.pattern_of(self.active_top()) {
            Some((pattern, _)) => pattern.write_text(into).ok_or(Status::BUFFER_TOO_SMALL),
            None => copy_bytes(b"app", into),
        }
    }

    fn brightness(&mut self) -> Result<u8> {
        Ok(match self.pattern_of(self.active_top()) {
            Some((pattern, _)) => pattern.brightness,
            None => 255,
        })
    }

    fn progress(&mut self) -> Result<Option<u16>> {
        Ok((self.progress != NO_PROGRESS).then_some(self.progress))
    }

    fn frame(&mut self, into: &mut [u8]) -> Result<usize> {
        let src = if self.active_top() == Top::App && self.app_dirty {
            &self.app_shown
        } else {
            &self.frame
        };
        let n = copy_bytes(src, into)?;
        if let Some((level, _)) = self.ceiling_in_force() {
            cap(&mut into[..n], level);
        }
        Ok(n)
    }

    fn hold_ceiling(&mut self, level: u8) -> Result<()> {
        let calling = self.calling;
        let full = self.ceilings.len() >= MAX_CEILINGS;
        match self.ceilings.iter_mut().find(|(c, _)| *c == calling) {
            Some(held) => held.1 = level,
            None if full => return Err(Status::BUSY),
            None => self.ceilings.push((calling, level)),
        }
        self.recap = true;
        Ok(())
    }

    fn release_ceiling(&mut self) -> Result<()> {
        self.drop_ceiling(self.calling);
        Ok(())
    }

    fn ceiling(&mut self) -> Result<Option<u8>> {
        Ok(self.ceiling_in_force().map(|(level, _)| level))
    }

    fn ceiling_holder(&mut self, into: &mut [u8]) -> Result<usize> {
        let mut out = SliceSink::new(into);
        let written = match self.ceiling_in_force() {
            None => out.write_str("none"),
            Some((_, Holder::Board)) => out.write_str("board"),
            Some((_, Holder::Caller(caller))) if caller.is_device() => {
                write!(out, "device {}", caller.0 & u64::from(u32::MAX))
            }
            Some((_, Holder::Caller(caller))) => write!(out, "caller {}", caller.0),
        };
        written.map_err(|_| Status::BUFFER_TOO_SMALL)?;
        Ok(out.bytes().len())
    }
}

/// Who holds a ceiling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    Board,
    Caller(CallerId),
}

/// Scales each LED of `frame` (4 bytes each, `[r, g, b, w]`) whose light is above `level` down to
/// it, keeping its colour. An LED's light is its brightest colour channel plus its white one: on an
/// RGB strip the white is added to each colour, so that sum is the most any channel is driven.
/// Each channel is rounded down, so the sum never passes `level`.
fn cap(frame: &mut [u8], level: u8) {
    let (leds, _) = frame.as_chunks_mut::<4>();
    for led in leds {
        let light = u16::from(led[0].max(led[1]).max(led[2])) + u16::from(led[3]);
        if light > u16::from(level) {
            for channel in led.iter_mut() {
                // channel <= light, so the quotient is at most level and fits in u8.
                *channel = (u16::from(*channel) * u16::from(level) / light) as u8;
            }
        }
    }
}

/// Copies `src` into `into`, or returns `BUFFER_TOO_SMALL`.
fn copy_bytes(src: &[u8], into: &mut [u8]) -> Result<usize> {
    let slot = into.get_mut(..src.len()).ok_or(Status::BUFFER_TOO_SMALL)?;
    slot.copy_from_slice(src);
    Ok(src.len())
}
