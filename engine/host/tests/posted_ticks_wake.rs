//! A posted tick that finishes wakes the daemon's loop only when the loop must act sooner than it
//! planned: when its device is due before the loop's next wake, as `Host::next_tick_ns` last said.
//! A tick due after it wakes nothing, so a board of many ticking devices does not wake the loop
//! once for each tick.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lemnos_core::{Config, Lifecycle, Result, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, Options, entry};
use lemnos_sim::SimBoard;

/// The next tick, when `HOLD` is set, says it has started and waits for `RELEASE`.
static HOLD: AtomicBool = AtomicBool::new(false);
static ENTERED: Mutex<Option<Sender<()>>> = Mutex::new(None);
static RELEASE: Mutex<Option<Receiver<()>>> = Mutex::new(None);
static TICKS: AtomicU32 = AtomicU32::new(0);

const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
[[devices]]\nid = \"g\"\ndriver = \"gate\"\n";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ticks every millisecond; one tick can be held open.
#[driver("gate", provides = [])]
pub struct Gate {}

impl Lifecycle for Gate {
    type Needs = GateNeeds;
    const TICKS: bool = true;

    fn start(_: GateNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {})
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        if HOLD.swap(false, Ordering::AcqRel) {
            if let Some(entered) = lock(&ENTERED).as_ref() {
                let _ = entered.send(());
            }
            if let Some(release) = lock(&RELEASE).as_ref() {
                let _ = release.recv();
            }
        }
        TICKS.fetch_add(1, Ordering::AcqRel);
        Some(now_ns + 1_000_000)
    }
}

/// Waits up to 20 s for `done`, looking every millisecond.
fn within(done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(20);
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    done()
}

#[test]
fn a_finished_tick_wakes_the_loop_only_when_due_before_its_plan() {
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *lock(&ENTERED) = Some(entered_tx);
    *lock(&RELEASE) = Some(release_rx);

    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Host::start(
        &parse(BOARD).unwrap(),
        &[entry::<Gate>()],
        Box::new(sim),
        Arc::new(clock.clone()),
        Options {
            call_deadline: Duration::from_secs(60),
            ..Options::default()
        },
    )
    .unwrap();
    let wakes = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&wakes);
    host.set_waker(move || {
        counted.fetch_add(1, Ordering::AcqRel);
    });

    // The loop posts the tick, and plans its wake while the tick runs: the device is left out,
    // so there is nothing to wake for. When the tick finishes, its device is due before that
    // plan, and the loop is woken.
    HOLD.store(true, Ordering::Release);
    clock.advance(Duration::from_millis(10));
    host.post_ticks();
    entered_rx
        .recv_timeout(Duration::from_secs(20))
        .expect("the tick started");
    assert_eq!(host.next_tick_ns(), None, "a running tick is left out");
    let before = wakes.load(Ordering::Acquire);
    release_tx.send(()).unwrap();
    assert!(
        within(|| wakes.load(Ordering::Acquire) > before),
        "a tick due before the loop's plan wakes it"
    );

    // The loop plans its wake for the device's next tick and posts it then. That tick finishes
    // with its device due a millisecond later, after the plan the loop wakes by anyway: nothing
    // wakes the loop for it.
    let planned = host.next_tick_ns().expect("the device is due again");
    clock.advance(Duration::from_millis(1));
    assert!(planned <= clock.now_ns());
    let ticks = TICKS.load(Ordering::Acquire);
    let before = wakes.load(Ordering::Acquire);
    host.post_ticks();
    assert!(within(|| TICKS.load(Ordering::Acquire) > ticks));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        wakes.load(Ordering::Acquire),
        before,
        "a tick due after the loop's plan wakes nothing"
    );
    host.shutdown();
}
