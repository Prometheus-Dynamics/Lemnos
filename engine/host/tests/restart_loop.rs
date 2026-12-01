//! A driver the host restarts again and again is flagged: more than `restart_warn` restarts of its
//! running driver within `restart_window` degrade the device, naming the count, the window and the
//! last cause, with one journal line as the count crosses and one as a whole window passes without
//! a restart. Here the driver blocks past the call deadline on each call, as a slow bus write does.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lemnos_core::{Config, Health, Lifecycle, MethodId, Result, Status, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{DeviceState, Host, Options, entry};
use lemnos_sim::{SimBoard, SimClock};

#[contract("blocker", version = 1)]
pub trait Blocking {
    /// Blocks `ms` milliseconds on the call.
    #[method(1)]
    fn block(&mut self, ms: u32) -> Result<()>;
    /// Panics: the driver binds and runs, then dies on its first call.
    #[method(2)]
    fn crash(&mut self) -> Result<()>;
}

#[driver("blocker", provides = [Blocking])]
pub struct Blocker {
    /// Calls answered, for nothing but a named field.
    calls: u32,
}

impl Lifecycle for Blocker {
    type Needs = BlockerNeeds;

    fn start(_: BlockerNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self { calls: 0 })
    }
}

/// Blocks begun and blocks ended, in every test of this file: equal once every abandoned call is
/// back.
static BEGUN: AtomicU32 = AtomicU32::new(0);
static ENDED: AtomicU32 = AtomicU32::new(0);

impl Blocking for Blocker {
    fn block(&mut self, ms: u32) -> Result<()> {
        self.calls += 1;
        BEGUN.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(u64::from(ms)));
        ENDED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn crash(&mut self) -> Result<()> {
        panic!("the blocker crashes, as asked");
    }
}

const BLOCK: MethodId = MethodId {
    contract: 0,
    method: 1,
};
const CRASH: MethodId = MethodId {
    contract: 0,
    method: 2,
};

const DEADLINE: Duration = Duration::from_millis(100);
/// Past the deadline, and short, so the abandoned call comes back soon.
const OVER_MS: u32 = 300;
const WINDOW: Duration = Duration::from_secs(60);
const WARN: u32 = 3;

static WARNINGS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn record_warning(text: &str) {
    WARNINGS.lock().unwrap().push(text.to_string());
}

/// The restart lines about device `id`: the crossing and the clearing.
fn restart_lines(id: &str) -> Vec<String> {
    let start = format!("device {id} (driver blocker): ");
    WARNINGS
        .lock()
        .unwrap()
        .iter()
        .filter(|w| w.starts_with(&start) && w.contains("restart"))
        .cloned()
        .collect()
}

fn host(id: &str) -> (Host, SimClock, u32) {
    lemnos_host::set_warning_sink(record_warning);
    let text = format!(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"{id}\"\ndriver = \"blocker\"\n"
    );
    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Host::start(
        &parse(&text).unwrap(),
        &[entry::<Blocker>()],
        Box::new(sim),
        Arc::new(clock.clone()),
        Options {
            call_deadline: DEADLINE,
            restart_warn: WARN,
            restart_window: WINDOW,
            ..Options::default()
        },
    )
    .unwrap();
    let index = host.device(id).unwrap().index;
    (host, clock, index)
}

/// One restart: a call that blocks past the deadline, then the rebind once the abandoned call has
/// come back. The host's clock moves only once the call is back, and then to the retry only
/// (1, 2, 4, 8 s as restarts follow each other), so four restarts stay inside the window however
/// slowly the machine runs. Returns when, on the host's clock, the restart was.
fn restart(host: &Host, clock: &SimClock, id: &str, index: u32) -> u64 {
    let at = clock.now_ns();
    assert_eq!(
        host.call(index, BLOCK, &OVER_MS.to_le_bytes(), &mut []),
        Err(Status::TIMED_OUT)
    );
    let until = Instant::now() + Duration::from_secs(30);
    while ENDED.load(Ordering::SeqCst) != BEGUN.load(Ordering::SeqCst) {
        assert!(Instant::now() < until, "the abandoned call never came back");
        std::thread::sleep(Duration::from_millis(10));
    }
    while host.device(id).unwrap().state != DeviceState::Running {
        assert!(Instant::now() < until, "device {id} never came back");
        if let Some(at) = host.next_retry_ns() {
            advance_to(clock, at);
        }
        host.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    at
}

/// One restart by a crash: the driver bound fine and dies on its first call, then the rebind.
/// Returns when, on the host's clock, the restart was.
fn crash(host: &Host, clock: &SimClock, id: &str, index: u32) -> u64 {
    let at = clock.now_ns();
    assert_eq!(host.call(index, CRASH, &[], &mut []), Err(Status::PANIC));
    let until = Instant::now() + Duration::from_secs(30);
    while host.device(id).unwrap().state != DeviceState::Running {
        assert!(Instant::now() < until, "device {id} never came back");
        if let Some(at) = host.next_retry_ns() {
            advance_to(clock, at);
        }
        host.tick();
        std::thread::sleep(Duration::from_millis(10));
    }
    at
}

/// Moves the host's clock to `at`.
fn advance_to(clock: &SimClock, at: u64) {
    clock.advance(Duration::from_nanos(at.saturating_sub(clock.now_ns())));
}

fn figures(host: &Host, id: &str) -> Vec<(&'static str, i64)> {
    host.device(id).unwrap().figures.iter().collect()
}

#[test]
fn restarted_again_and_again_it_degrades_with_the_reason_and_clears_after_a_quiet_window() {
    let (host, clock, index) = host("loop");
    for _ in 0..WARN {
        restart(&host, &clock, "loop", index);
    }
    // As many restarts as the warning allows: still running ok, and nothing said.
    assert_eq!(host.device("loop").unwrap().health, Health::Ok);
    assert!(
        restart_lines("loop").is_empty(),
        "{:?}",
        restart_lines("loop")
    );

    // One more crosses it.
    restart(&host, &clock, "loop", index);
    let device = host.device("loop").unwrap();
    assert_eq!(device.state, DeviceState::Running);
    assert_eq!(
        device.health,
        Health::Degraded("restarted again and again: a call ran past its deadline")
    );
    assert_eq!(
        figures(&host, "loop"),
        [("restarts", 4), ("window_s", 60), ("deadline_ms", 100)]
    );
    let lines = restart_lines("loop");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with(
            "device loop (driver blocker): restarted 4 times in 60 s, the last because a call ran past its 100 ms deadline;"
        ),
        "{lines:?}"
    );

    // The loop goes on: no more lines, the count goes up.
    let last = restart(&host, &clock, "loop", index);
    assert_eq!(restart_lines("loop").len(), 1);
    assert_eq!(figures(&host, "loop")[0], ("restarts", 5));

    // Short of a whole window without a restart, the warning stands.
    let window = u64::try_from(WINDOW.as_nanos()).unwrap();
    advance_to(&clock, last + window - 1);
    assert!(matches!(
        host.device("loop").unwrap().health,
        Health::Degraded(_)
    ));
    // A whole window: it clears, once.
    advance_to(&clock, last + window);
    assert_eq!(host.device("loop").unwrap().health, Health::Ok);
    assert!(figures(&host, "loop").is_empty());
    assert_eq!(host.device("loop").unwrap().health, Health::Ok);
    let lines = restart_lines("loop");
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(
        lines[1],
        "device loop (driver blocker): no restart in 60 s; the restart warning clears"
    );
}

#[test]
fn restarts_spread_wider_than_the_window_never_warn() {
    let (host, clock, index) = host("spread");
    for _ in 0..(WARN * 3) {
        restart(&host, &clock, "spread", index);
        clock.advance(WINDOW / WARN);
        assert_eq!(host.device("spread").unwrap().health, Health::Ok);
    }
    assert!(
        restart_lines("spread").is_empty(),
        "{:?}",
        restart_lines("spread")
    );
}

#[test]
fn a_driver_that_binds_and_dies_soon_after_again_and_again_crosses_the_warning() {
    // Each bind succeeds, so the device never reads failed for a bind: only the restarts show it.
    let (host, clock, index) = host("crashing");
    for _ in 0..WARN {
        crash(&host, &clock, "crashing", index);
        assert_eq!(host.device("crashing").unwrap().health, Health::Ok);
    }
    assert!(restart_lines("crashing").is_empty());
    crash(&host, &clock, "crashing", index);
    assert_eq!(
        host.device("crashing").unwrap().health,
        Health::Degraded("restarted again and again: its driver panicked")
    );
    assert_eq!(
        figures(&host, "crashing"),
        [("restarts", 4), ("window_s", 60)]
    );
    let lines = restart_lines("crashing");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with(
            "device crashing (driver blocker): restarted 4 times in 60 s, the last because the driver panicked;"
        ),
        "{lines:?}"
    );
}
