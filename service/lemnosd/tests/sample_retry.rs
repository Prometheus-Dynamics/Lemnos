//! Failing subscription reads back off exponentially (capped at 8 s) instead of hammering the
//! failing device at its subscription period, and reset immediately to the normal period on the
//! first successful read.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use lemnos_client::Client;
use lemnos_core::{Config, Lifecycle, Result, Status, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{Options, entry};
use lemnos_sim::SimBoard;
use lemnosd::{Config as ServiceConfig, Service};

static FAILING: AtomicBool = AtomicBool::new(true);
static READS: AtomicU32 = AtomicU32::new(0);

#[contract("test.sample_retry", version = 1)]
trait FlakyReading {
    #[method(1, reading = number)]
    fn value(&mut self) -> Result<u32>;
}

#[driver("test-flaky-reading", provides = [FlakyReading])]
struct FlakyDriver {}

impl Lifecycle for FlakyDriver {
    type Needs = FlakyDriverNeeds;
    fn start(_: FlakyDriverNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {})
    }
}

impl FlakyReading for FlakyDriver {
    fn value(&mut self) -> Result<u32> {
        let n = READS.fetch_add(1, Ordering::SeqCst) + 1;
        if FAILING.load(Ordering::SeqCst) {
            Err(Status::IO)
        } else {
            Ok(n)
        }
    }
}

#[test]
fn failing_subscription_backs_off_and_resets_immediately_on_recovery() {
    FAILING.store(true, Ordering::SeqCst);
    READS.store(0, Ordering::SeqCst);

    let dir = lemnos_socket_dir::scratch_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let socket = lemnos_socket_dir::socket(&dir, "sock").unwrap();

    let board = parse(
        "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
         [[devices]]\nid = \"flaky\"\ndriver = \"test-flaky-reading\"\n",
    )
    .unwrap();
    let service = Service::start(ServiceConfig {
        socket: socket.clone(),
        name: "t".to_owned(),
        board,
        drivers: vec![entry::<FlakyDriver>()],
        backend: Box::new(SimBoard::new()),
        options: Options {
            read_floor: Duration::from_millis(10),
            ..Options::default()
        },
    })
    .unwrap();

    let client = Client::connect(&socket, "test").unwrap();
    let mut handle = client.open_tag("flaky", "test.sample_retry/1").unwrap();
    // Subscribe at 10 ms period. Without backoff, 300 ms would trigger ~30 reads; with exponential
    // doubling (20 + 40 + 80 + 160 = 300 ms), at most ~6 reads happen.
    let sub = client.subscribe(&mut handle, 1, 10_000, false).unwrap();
    assert_eq!(sub.period_us, 10_000);
    std::thread::sleep(Duration::from_millis(300));
    let failed_reads = READS.load(Ordering::SeqCst);
    assert!(
        (2..=10).contains(&failed_reads),
        "expected exponential backoff (2..=10 reads in 300 ms at 10 ms period), got {failed_reads}"
    );

    // Clear the fault: once the next backed-off retry succeeds, backoff resets immediately and
    // subsequent samples arrive at ~10 ms cadence.
    FAILING.store(false, Ordering::SeqCst);
    let mut buf = [0u8; 16];
    let first = client
        .next_value(&mut buf, Duration::from_secs(3))
        .unwrap()
        .expect("first value after recovery");
    assert_eq!(first.len, 4);

    let began = Instant::now();
    for _ in 0..5 {
        let got = client
            .next_value(&mut buf, Duration::from_secs(1))
            .unwrap()
            .expect("fast cadence after reset");
        assert_eq!(got.len, 4);
    }
    let elapsed = began.elapsed();
    assert!(
        elapsed < Duration::from_millis(400),
        "backoff did not reset on recovery: 5 samples took {elapsed:?}"
    );

    client.unsubscribe(sub.id).unwrap();
    drop(handle);
    drop(client);
    service.stop();
    let _ = std::fs::remove_dir_all(&dir);
}
