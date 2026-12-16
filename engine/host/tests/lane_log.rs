//! The lane log: each call and tick a device's lane runs is told to the log set with
//! `set_lane_log`, with how long it waited for the lane and how long it ran, and a tick with when
//! it was due. In its own test binary: the log is the process's.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lemnos_core::{CallerId, Lifecycle, MethodId, Result, Status, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, LaneLog, LaneRecord, Options, entry, set_lane_log};
use lemnos_sim::SimBoard;

const SLOW: Duration = Duration::from_millis(60);

#[contract("example.timed", version = 1)]
pub trait Timed {
    /// Sleeps for `SLOW` on the lane.
    #[method(1)]
    fn slow(&mut self) -> Result<()>;
    #[method(2)]
    fn quick(&mut self) -> Result<u32>;
}

#[driver("timed", provides = [Timed])]
pub struct Driver {
    ticks: u32,
}

impl Lifecycle for Driver {
    type Needs = DriverNeeds;
    const TICKS: bool = true;
    fn start(_: DriverNeeds, _: &lemnos_core::Config<'_>) -> Result<Self> {
        Ok(Self { ticks: 0 })
    }
    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        self.ticks += 1;
        Some(now_ns + 10_000_000)
    }
}

impl Timed for Driver {
    fn slow(&mut self) -> Result<()> {
        std::thread::sleep(SLOW);
        Ok(())
    }
    fn quick(&mut self) -> Result<u32> {
        Ok(7)
    }
}

#[derive(Default)]
struct Kept(Mutex<Vec<LaneRecord>>);

impl LaneLog for Kept {
    fn record(&self, record: &LaneRecord) {
        self.0.lock().unwrap().push(*record);
    }
}

fn method(id: u16) -> MethodId {
    MethodId {
        contract: 0,
        method: id,
    }
}

#[test]
fn each_call_and_tick_is_logged_with_its_wait_and_run_time() {
    let kept = Arc::new(Kept::default());
    set_lane_log(Arc::clone(&kept) as Arc<dyn LaneLog>);
    let sim = SimBoard::new();
    let clock = sim.clock();
    let text = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
                [[devices]]\nid = \"d\"\ndriver = \"timed\"\n";
    let host = Arc::new(
        Host::start(
            &parse(text).unwrap(),
            &[entry::<Driver>()],
            Box::new(sim),
            Arc::new(clock.clone()),
            Options::default(),
        )
        .unwrap(),
    );
    let device = host.device("d").unwrap().index;

    // The tick due 10 ms after the last, run 15 ms after it: 5 ms late on the host's clock.
    host.tick();
    clock.advance(Duration::from_millis(15));
    host.tick();
    let tick = *kept
        .0
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|r| r.call.is_none())
        .unwrap();
    assert_eq!(tick.device, device);
    assert_eq!(tick.status, Status::OK);
    assert_eq!(tick.asked_ns - tick.due_ns, 5_000_000, "{tick:?}");

    // A quick call queued behind a slow one waits for it, and runs quickly.
    kept.0.lock().unwrap().clear();
    let slow = {
        let host = Arc::clone(&host);
        std::thread::spawn(move || host.call_as(CallerId(1), device, method(1), &[], &mut []))
    };
    std::thread::sleep(SLOW / 4);
    let mut reply = [0u8; 4];
    assert_eq!(
        host.call_as(CallerId(2), device, method(2), &[], &mut reply),
        Ok(4)
    );
    assert_eq!(slow.join().unwrap(), Ok(0));
    let records = kept.0.lock().unwrap().clone();
    let of = |caller| {
        *records
            .iter()
            .find(|r| r.call.is_some_and(|(_, c)| c == CallerId(caller)))
            .unwrap()
    };
    let (slow, quick) = (of(1), of(2));
    assert_eq!(slow.call, Some((method(1), CallerId(1))));
    assert!(slow.ran_ns >= SLOW.as_nanos() as u64, "{slow:?}");
    assert!(quick.waited_ns >= (SLOW / 2).as_nanos() as u64, "{quick:?}");
    assert!(quick.ran_ns < (SLOW / 2).as_nanos() as u64, "{quick:?}");
    assert_eq!(
        (slow.status, quick.status, quick.due_ns),
        (Status::OK, Status::OK, 0)
    );
}
