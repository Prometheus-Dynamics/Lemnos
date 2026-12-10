//! Posted ticks allocate nothing in the steady state: once its ticker threads are started, a
//! post, the ticker that runs the tick on the device's lane, and the wake after it allocate
//! nothing on any thread. The only test in its binary, so no other test moves the count.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use lemnos_core::{Config, Lifecycle, Result, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, Options, entry};
use lemnos_measure::test_alloc::{Counting, TOTAL, allocations};
use lemnos_sim::SimBoard;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

static TICKS: AtomicU32 = AtomicU32::new(0);

/// Two devices with no bus, so each has a lane of its own.
const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
[[devices]]\nid = \"a\"\ndriver = \"counter\"\n\
[[devices]]\nid = \"b\"\ndriver = \"counter\"\n";

/// Ticks every millisecond, and counts its ticks.
#[driver("counter", provides = [])]
pub struct Counter {}

impl Lifecycle for Counter {
    type Needs = CounterNeeds;
    const TICKS: bool = true;

    fn start(_: CounterNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {})
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        TICKS.fetch_add(1, Ordering::AcqRel);
        Some(now_ns + 1_000_000)
    }
}

/// Moves the clock a tick on and posts until both devices have ticked, as the daemon's loop
/// posts at each wake.
fn round(host: &Host, clock: &lemnos_sim::SimClock) {
    let before = TICKS.load(Ordering::Acquire);
    clock.advance(Duration::from_millis(2));
    let until = Instant::now() + Duration::from_secs(20);
    while TICKS.load(Ordering::Acquire) < before + 2 {
        assert!(Instant::now() < until, "both devices ticked");
        host.post_ticks();
        std::thread::yield_now();
    }
}

#[test]
fn posted_ticks_allocate_nothing_in_the_steady_state() {
    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Host::start(
        &parse(BOARD).unwrap(),
        &[entry::<Counter>()],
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
    // The first rounds start the ticker threads and whatever the host's paths need once.
    for _ in 0..64 {
        round(&host, &clock);
    }
    let total_before = TOTAL.load(Ordering::Acquire);
    let ((), own) = allocations(|| {
        for _ in 0..1000 {
            round(&host, &clock);
        }
    });
    let total = TOTAL.load(Ordering::Acquire) - total_before;
    assert!(wakes.load(Ordering::Acquire) > 0, "the loop was told");
    assert_eq!(own, 0, "posting allocates nothing");
    assert_eq!(total, 0, "the ticker threads allocate nothing");
    host.shutdown();
}
