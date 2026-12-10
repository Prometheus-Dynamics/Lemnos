//! Ticks posted with `Host::post_ticks`: each runs on its own device's lane, and the caller never
//! waits for one. A driver whose tick takes long (a whole job of USB transfers, say) delays no
//! other device's tick and not the loop that posts them. Fails on the host that ran each due tick
//! in turn and waited for it: the post returned only when the held tick did, and the other
//! device's ticks waited behind it.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lemnos_core::{Config, Lifecycle, Result, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, Options, entry};
use lemnos_sim::SimBoard;

/// The next tick of `slow`, when `HOLD` is set, says it has started and waits for `RELEASE`.
static HOLD: AtomicBool = AtomicBool::new(false);
static ENTERED: Mutex<Option<Sender<()>>> = Mutex::new(None);
static RELEASE: Mutex<Option<Receiver<()>>> = Mutex::new(None);
static SLOW_TICKS: AtomicU32 = AtomicU32::new(0);
static FAST_TICKS: AtomicU32 = AtomicU32::new(0);

/// Two devices with no bus, so each has a lane of its own.
const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
[[devices]]\nid = \"slow\"\ndriver = \"slow\"\n\
[[devices]]\nid = \"fast\"\ndriver = \"fast\"\n";

const MS: u64 = 1_000_000;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ticks every millisecond; one tick can be held open.
#[driver("slow", provides = [])]
pub struct Slow {}

impl Lifecycle for Slow {
    type Needs = SlowNeeds;
    const TICKS: bool = true;

    fn start(_: SlowNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {})
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        SLOW_TICKS.fetch_add(1, Ordering::AcqRel);
        if HOLD.swap(false, Ordering::AcqRel) {
            if let Some(entered) = lock(&ENTERED).as_ref() {
                let _ = entered.send(());
            }
            if let Some(release) = lock(&RELEASE).as_ref() {
                let _ = release.recv();
            }
        }
        Some(now_ns + MS)
    }
}

/// Ticks every millisecond, and counts its ticks.
#[driver("fast", provides = [])]
pub struct Fast {}

impl Lifecycle for Fast {
    type Needs = FastNeeds;
    const TICKS: bool = true;

    fn start(_: FastNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {})
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        FAST_TICKS.fetch_add(1, Ordering::AcqRel);
        Some(now_ns + MS)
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
fn a_held_tick_delays_neither_the_post_nor_another_devices_ticks() {
    let (entered_tx, entered_rx) = channel();
    let (release_tx, release_rx) = channel();
    *lock(&ENTERED) = Some(entered_tx);
    *lock(&RELEASE) = Some(release_rx);

    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Host::start(
        &parse(BOARD).unwrap(),
        &[entry::<Slow>(), entry::<Fast>()],
        Box::new(sim),
        Arc::new(clock.clone()),
        // The held tick is not a hang: the deadline is well past the hold.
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

    HOLD.store(true, Ordering::Release);
    clock.advance(Duration::from_millis(10));
    std::thread::scope(|s| {
        // The post returns while `slow`'s tick is held.
        let posting = s.spawn(|| host.post_ticks());
        entered_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("slow's tick started");
        let returned = within(|| posting.is_finished());

        // `fast` ticks on while `slow`'s tick is held, at every post, and `slow` is not posted
        // again: its tick has not finished.
        let mut fast_kept_on = returned;
        for _ in 0..3 {
            if !fast_kept_on {
                break;
            }
            let before = FAST_TICKS.load(Ordering::Acquire);
            clock.advance(Duration::from_millis(10));
            // Posted again until it runs, as the daemon's loop posts at each wake: `fast`'s last
            // tick may not have finished when the clock moved.
            fast_kept_on = within(|| {
                host.post_ticks();
                FAST_TICKS.load(Ordering::Acquire) > before
            });
        }
        // Nor is `slow` due to the loop's next wake while its tick runs, so the loop sleeps:
        // only `fast`'s next tick, a millisecond on, is.
        let now = clock.now_ns();
        let loop_sleeps = within(|| host.next_tick_ns().is_some_and(|at| at > now));
        // And a tick run in turn leaves it to its posted tick: it returns, not waiting for it.
        let in_turn = s.spawn(|| host.run_ticks());
        let in_turn_returned = within(|| in_turn.is_finished());
        let slow_during = SLOW_TICKS.load(Ordering::Acquire);

        release_tx.send(()).unwrap();
        posting.join().unwrap();
        assert!(returned, "post_ticks returned while a tick was held");
        assert!(
            fast_kept_on,
            "fast ticked at each post while slow's tick was held"
        );
        assert_eq!(
            slow_during, 1,
            "slow was not posted again while its tick ran"
        );
        in_turn.join().unwrap();
        assert!(in_turn_returned, "run_ticks left slow to its posted tick");
        assert!(
            loop_sleeps,
            "the loop's next wake leaves out a tick still running"
        );
    });

    // No second tick of `slow` was waiting behind the held one: none runs now, with the clock
    // where it was.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        SLOW_TICKS.load(Ordering::Acquire),
        1,
        "slow was posted once"
    );

    // Its tick done, `slow` is due again at the next post. (When a finished tick wakes the loop
    // is `posted_ticks_wake.rs`.)
    let slow_after = SLOW_TICKS.load(Ordering::Acquire);
    assert!(
        within(|| {
            clock.advance(Duration::from_millis(10));
            host.post_ticks();
            SLOW_TICKS.load(Ordering::Acquire) > slow_after
        }),
        "slow ticks again once its held tick is done"
    );
    host.shutdown();
}
