//! A keep-alive device (a hardware watchdog) is fed through the host's start, not only once the
//! daemon is healthy: a board whose binds together take longer than the watchdog's timeout is fed
//! after each bind. The clock is the simulated one: a bind that takes time moves it, so the tests
//! decide nothing by the wall clock.

mod test_options;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use lemnos_core::{
    Config, ConfigError, Key, Kind, Lifecycle, LocalCaller, Provider, Result, Tag, contract, driver,
};
use lemnos_host::board::parse;
use lemnos_host::{Host, HostError, Liveness, Options, entry};
use lemnos_sim::{SimBoard, SimClock};

/// The watchdog's timeout, in the simulated clock.
const TIMEOUT_NS: u64 = 15_000_000_000;
/// The board's slow binds: each takes just under the call deadline, and there are more than fit
/// in the timeout.
const SLOW_BINDS: usize = 8;
const SLOW_MS: i64 = 1_900;

#[contract("feeder", version = 1)]
pub trait Feeder {
    /// Feeds so far.
    #[method(1)]
    fn feeds(&mut self) -> Result<u32>;
}

#[contract("slow", version = 1)]
pub trait Slow {
    #[method(1)]
    fn bound(&mut self) -> Result<u32>;
}

/// What the fake watchdog and the fake binds share: the clock, when the watchdog was last fed, how
/// often, and the longest stretch the watchdog went unfed as seen by a bind.
struct World {
    clock: SimClock,
    last_fed: AtomicU64,
    feeds: AtomicU32,
    longest_gap: AtomicU64,
}

static WORLD: OnceLock<Mutex<Option<Arc<World>>>> = OnceLock::new();
/// The tests here share the statics above, so each runs alone.
static SERIAL: Mutex<()> = Mutex::new(());

fn world() -> Arc<World> {
    WORLD
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .expect("a test set the world")
}

/// Records the watchdog's unfed stretch at `now`.
fn note_gap(world: &World, now: u64) {
    let gap = now.saturating_sub(world.last_fed.load(Ordering::SeqCst));
    world.longest_gap.fetch_max(gap, Ordering::SeqCst);
}

/// The fake watchdog: each tick is a feed, and it asks again in a second.
#[driver("feeder", provides = [Feeder])]
pub struct FakeWatchdog {
    feeds: Arc<AtomicU32>,
}

impl Lifecycle for FakeWatchdog {
    type Needs = FakeWatchdogNeeds;

    fn check_config<'a>(_cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        Ok(())
    }

    const TICKS: bool = true;

    fn start(_: FakeWatchdogNeeds, _cfg: &Config<'_>) -> Result<Self> {
        Ok(Self {
            feeds: Arc::new(AtomicU32::new(0)),
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        let world = world();
        world.last_fed.store(now_ns, Ordering::SeqCst);
        world.feeds.fetch_add(1, Ordering::SeqCst);
        self.feeds.fetch_add(1, Ordering::SeqCst);
        Some(now_ns + 1_000_000_000)
    }
}

impl Feeder for FakeWatchdog {
    fn feeds(&mut self) -> Result<u32> {
        Ok(self.feeds.load(Ordering::SeqCst))
    }
}

/// A device whose bind takes `start_ms` of simulated time, as a slow bus would.
#[driver("slow", provides = [Slow])]
pub struct SlowBind {}

impl Lifecycle for SlowBind {
    type Needs = SlowBindNeeds;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(&[Key::required("start_ms", Kind::Int)])
    }

    fn start(_: SlowBindNeeds, cfg: &Config<'_>) -> Result<Self> {
        let world = world();
        note_gap(&world, world.clock.now_ns());
        world.clock.advance(Duration::from_millis(
            cfg.int("start_ms").unwrap_or(0) as u64
        ));
        note_gap(&world, world.clock.now_ns());
        Ok(Self {})
    }
}

impl Slow for SlowBind {
    fn bound(&mut self) -> Result<u32> {
        Ok(1)
    }
}

/// The board's text: [`SLOW_BINDS`] slow devices, then the watchdog last in the file (so an order
/// that is the file's would bind it last). With `each`, an `[[each]]` entry as well, which makes the
/// host's start call the backend's `find` on the start thread, after the binds.
fn board_text(each: bool) -> String {
    let mut text = String::from(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"start-feed\"\n",
    );
    for at in 0..SLOW_BINDS {
        text.push_str(&format!(
            "[[devices]]\nid = \"slow{at}\"\ndriver = \"slow\"\nconfig = {{ start_ms = {SLOW_MS} }}\n"
        ));
    }
    text.push_str("[[devices]]\nid = \"dog\"\ndriver = \"feeder\"\nkeepalive = true\n");
    if each {
        text.push_str(
            "[[each]]\nid = \"found\"\ndriver = \"slow\"\nmatch = \"fake:*\"\nneed = \"fake\"\nconfig = { start_ms = 1 }\n",
        );
    }
    text
}

/// Sets the world the fake devices read: the clock, and the watchdog fed by the root phase at time zero.
fn set_world(clock: &SimClock) {
    *WORLD
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(World {
        clock: clock.clone(),
        last_fed: AtomicU64::new(clock.now_ns()),
        feeds: AtomicU32::new(0),
        longest_gap: AtomicU64::new(0),
    }));
}

/// A board of [`SLOW_BINDS`] slow devices and the watchdog, with the sim clock as the host's clock.
fn start(options: Options) -> (Host, SimClock) {
    let sim = SimBoard::new();
    let clock = sim.clock();
    set_world(&clock);
    let host = Host::start(
        &parse(&board_text(false)).unwrap(),
        &[entry::<FakeWatchdog>(), entry::<SlowBind>()],
        Box::new(sim),
        Arc::new(clock.clone()),
        options,
    )
    .unwrap();
    (host, clock)
}

/// The sim's backend, except that its `find` blocks once, until the test releases it. The host calls
/// `find` on its start thread, after every bind, with the backend held: a start stuck there is stuck
/// on the start thread, outside any lane's deadline.
struct Stuck {
    sim: SimBoard,
    armed: AtomicBool,
    entered: Mutex<Sender<()>>,
    release: Mutex<Receiver<()>>,
}

impl Provider for Stuck {
    fn provided(&self, need: &str) -> bool {
        self.sim.provided(need)
    }

    fn device(&mut self, need: &str, tag: Tag) -> Result<LocalCaller> {
        self.sim.device(need, tag)
    }

    fn find(&self, pattern: &str, found: &mut dyn FnMut(&str)) -> Result<()> {
        if self.armed.swap(false, Ordering::SeqCst) {
            let entered = self
                .entered
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = entered.send(());
            let release = self
                .release
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = release.recv();
        }
        Provider::find(&self.sim, pattern, found)
    }
}

/// Starts the board on a thread of its own, with the backend that blocks in its `find`. Returns the
/// start's handle, the clock, the signal that the start is stuck, and the release.
type StuckStart = (
    std::thread::JoinHandle<core::result::Result<Host, HostError>>,
    SimClock,
    Receiver<()>,
    Sender<()>,
);

fn start_stuck(options: Options) -> StuckStart {
    let sim = SimBoard::new();
    let clock = sim.clock();
    set_world(&clock);
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    let backend = Stuck {
        sim,
        armed: AtomicBool::new(true),
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    };
    let text = board_text(true);
    let start_clock = clock.clone();
    let handle = std::thread::spawn(move || {
        Host::start(
            &parse(&text).unwrap(),
            &[entry::<FakeWatchdog>(), entry::<SlowBind>()],
            Box::new(backend),
            Arc::new(start_clock),
            options,
        )
    });
    (handle, clock, entered_rx, release_tx)
}

fn fed_options() -> Options {
    Options {
        feed_keepalive_at_start: true,
        ..test_options::options()
    }
}

#[test]
fn a_start_whose_binds_outlast_the_watchdog_timeout_feeds_it_throughout() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (host, _clock) = start(fed_options());
    let world = world();
    let longest = world.longest_gap.load(Ordering::SeqCst);
    assert!(
        longest <= TIMEOUT_NS,
        "the watchdog went {longest} ns unfed during the start, past its {TIMEOUT_NS} ns timeout"
    );
    assert!(
        world.feeds.load(Ordering::SeqCst) > 0,
        "fed during the start"
    );
    drop(host);
}

#[test]
fn without_the_start_feed_the_same_start_leaves_the_watchdog_unfed_past_its_timeout() {
    // The same board with the start feed off: the watchdog is not fed while the binds run, so
    // it expires. The rule that the feed is the daemon's to give is the option's.
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (host, _clock) = start(test_options::options());
    let world = world();
    assert_eq!(
        world.feeds.load(Ordering::SeqCst),
        0,
        "with no start feed the start feeds nothing"
    );
    assert!(
        world.longest_gap.load(Ordering::SeqCst) > TIMEOUT_NS,
        "with no start feed the watchdog goes unfed past its timeout"
    );
    drop(host);
}

/// A liveness the test sets.
struct Gate(Arc<std::sync::atomic::AtomicBool>);

impl Liveness for Gate {
    fn alive(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn a_start_stuck_on_the_start_thread_gets_no_feed_while_it_is_stuck() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (handle, clock, entered, release) = start_stuck(fed_options());
    // The start has reached the backend's `find`, after every bind: it is stuck there, on the start
    // thread. Its feeds through the binds are done.
    entered
        .recv()
        .expect("the start reaches the backend's find");
    let at_block = world().feeds.load(Ordering::SeqCst);
    assert!(
        at_block > 0,
        "the binds fed the watchdog before the start got stuck"
    );
    // Simulated time runs past the timeout while the start is stuck: nothing feeds.
    clock.advance(Duration::from_secs(20));
    assert_eq!(
        world().feeds.load(Ordering::SeqCst),
        at_block,
        "a stuck start feeds nothing"
    );
    release.send(()).expect("the start is still waiting");
    let host = handle.join().unwrap().unwrap();
    assert_eq!(
        world().feeds.load(Ordering::SeqCst),
        at_block,
        "no feed when the stuck start ends"
    );
    drop(host);
}

#[test]
fn once_the_start_is_over_only_the_liveness_feeds_the_watchdog() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (host, clock) = start(fed_options());
    let after_start = world().feeds.load(Ordering::SeqCst);
    let last_start_feed = world().last_fed.load(Ordering::SeqCst);
    // The daemon is never healthy (no liveness is set): the run loop feeds nothing, however long
    // the simulated clock runs past the watchdog's timeout.
    for _ in 0..2_000 {
        clock.advance(Duration::from_millis(10));
        host.run_ticks();
    }
    assert!(
        clock.now_ns() - last_start_feed > TIMEOUT_NS,
        "the clock ran past the timeout after the last start feed"
    );
    assert_eq!(
        world().feeds.load(Ordering::SeqCst),
        after_start,
        "zero feeds beyond the last start feed while the daemon is never healthy"
    );
    // Healthy again: the run loop feeds.
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    host.set_liveness(Arc::new(Gate(alive)));
    clock.advance(Duration::from_millis(1_000));
    host.run_ticks();
    assert!(world().feeds.load(Ordering::SeqCst) > after_start);
}
