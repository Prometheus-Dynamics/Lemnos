//! A producer whose tick never returns (its capture thread blocked in the kernel, say) stalls its
//! stream as a failure of its own: the host judges the tick hung past its deadline, lets the driver
//! go, and the stream reads retrying with the reason, though the driver itself never said so.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use lemnos_core::{CallerId, Config, Lifecycle, Result, StreamHandle, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, Options, entry};
use lemnos_sim::SimBoard;
use lemnos_wire::ring::producer;

/// Whether the next tick blocks until the test lets it go.
static BLOCK: AtomicBool = AtomicBool::new(false);
static GATE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

#[contract("example.blocking", version = 1)]
pub trait Blocking {
    #[method(1)]
    fn ping(&mut self) -> Result<u32>;
}

#[driver("blocking", provides = [Blocking])]
pub struct Producer {
    #[needs(free)]
    frames: StreamHandle,
}

impl Lifecycle for Producer {
    type Needs = ProducerNeeds;
    const TICKS: bool = true;

    fn start(needs: ProducerNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            frames: needs.frames,
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        if BLOCK.swap(false, Ordering::AcqRel) {
            let (lock, released) = &GATE;
            let mut open = lock.lock().unwrap();
            while !*open {
                open = released.wait(open).unwrap();
            }
        }
        Some(now_ns + 1_000_000)
    }
}

impl Blocking for Producer {
    fn ping(&mut self) -> Result<u32> {
        let _ = &self.frames;
        Ok(1)
    }
}

const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"cam\"\ndriver = \"blocking\"\n\
    [devices.streams.frames]\nbuffers = 2\nbuffer_bytes = 16\n";

/// Fails without the host's deadline on a tick: the stream read running while no frame could come.
#[test]
fn a_tick_that_never_returns_stalls_the_stream_as_the_devices_own_failure() {
    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Host::start(
        &parse(BOARD).unwrap(),
        &[entry::<Producer>()],
        Box::new(sim),
        Arc::new(clock.clone()),
        Options {
            call_deadline: Duration::from_millis(100),
            ..Options::default()
        },
    )
    .unwrap();
    let consumer = host
        .stream_attach(0, "frames", CallerId(7))
        .unwrap()
        .consumer()
        .unwrap();
    assert_eq!(consumer.producer().unwrap().state, producer::RUNNING);
    BLOCK.store(true, Ordering::Release);
    clock.advance(Duration::from_millis(2));
    // Returns once the tick is judged hung: the ticks are waited for up to their deadline.
    host.tick();
    let words = consumer.producer().unwrap();
    let stall = host.device("cam").unwrap().last_stall;
    {
        let (lock, released) = &GATE;
        *lock.lock().unwrap() = true;
        released.notify_all();
    }
    assert_eq!(words.state, producer::RETRYING, "{words:?}");
    let reason = stall.expect("the stall is kept").reason;
    assert!(
        reason.contains("did not finish in time"),
        "the reason names the hang: {reason}"
    );
}
