//! The daemon's health summary (`Client::health` / `DAEMON_HEALTH`): liveness and counts of
//! running, degraded, failed, retrying and off devices.

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use common::start_board;
use lemnos_client::{Client, DaemonHealth};
use lemnos_core::{Config as DriverConfig, Health, Lifecycle, Result, contract, driver};
use lemnos_host::entry;
use lemnos_sim::SimBoard;
use lemnos_wire::{Frame, LemnosName, Tail, append, decode, health};

static LEVEL: AtomicU8 = AtomicU8::new(0);

#[contract("health-summary-knob", version = 1)]
pub trait SummaryKnob {
    #[method(1)]
    fn ping(&mut self) -> Result<u32>;
}

#[driver("health-summary-knob", provides = [SummaryKnob])]
pub struct Knob {}

impl Lifecycle for Knob {
    type Needs = KnobNeeds;

    fn start(_: KnobNeeds, _: &DriverConfig<'_>) -> Result<Self> {
        Ok(Self {})
    }

    fn health(&self) -> Health {
        match LEVEL.load(Ordering::Relaxed) {
            0 => Health::Ok,
            1 => Health::Degraded("degraded for test"),
            3 => Health::Held("held for test"),
            _ => Health::Failed("failed for test"),
        }
    }
}

impl SummaryKnob for Knob {
    fn ping(&mut self) -> Result<u32> {
        Ok(1)
    }
}

/// A client from before `knows`: its hello carries none.
struct Older {
    stream: UnixStream,
    buf: Vec<u8>,
}

impl Older {
    fn connect(socket: &std::path::Path) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut older = Self {
            stream,
            buf: Vec::new(),
        };
        older.send(&Frame::Hello {
            core: lemnos_wire::CORE_HASH,
            parts: Tail(&lemnos_wire::PART_BYTES[..]),
            lemnos: LemnosName(lemnos_wire::LEMNOS),
            version: lemnos_wire::VERSION,
            name: "older",
            events: false,
            knows: Tail(0),
        });
        older.next(|frame| assert!(matches!(frame, Frame::Welcome { .. })));
        older
    }

    fn send(&mut self, frame: &Frame<'_>) {
        let mut out = Vec::new();
        append(frame, &mut out).unwrap();
        self.stream.write_all(&out).unwrap();
    }

    fn next<T>(&mut self, read: impl FnOnce(Frame<'_>) -> T) -> T {
        loop {
            if let Some((_, used)) = decode(&self.buf).unwrap() {
                let out = read(decode(&self.buf).unwrap().unwrap().0);
                self.buf.drain(..used);
                return out;
            }
            let mut chunk = [0; 4096];
            let n = self.stream.read(&mut chunk).expect("an answer");
            assert!(n > 0, "the service closed the connection");
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// The health code of the device named `name` in a list, and the failed and held counts.
    fn health_of(&mut self, name: &str) -> (u8, u32, u32) {
        self.send(&Frame::List { id: 1 });
        let mut code = None;
        loop {
            let done = self.next(|frame| match frame {
                Frame::Device {
                    name: n, health, ..
                } => {
                    if n == name {
                        code = Some(health);
                    }
                    false
                }
                Frame::ListDone { .. } => true,
                other => panic!("in a list: {other:?}"),
            });
            if done {
                break;
            }
        }
        self.send(&Frame::Health { id: 2 });
        let (failed, held) = self.next(|frame| match frame {
            Frame::HealthIs { failed, held, .. } => (failed, held.0),
            other => panic!("not a health answer: {other:?}"),
        });
        (code.expect("the device is listed"), failed, held)
    }
}

fn wait_health(client: &Client, what: &str, mut matches: impl FnMut(DaemonHealth) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let health = client.health().expect("health");
        if matches(health) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}; last health was {health:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn daemon_health_reports_liveness_and_device_state_and_health_counts() {
    LEVEL.store(0, Ordering::Relaxed);
    let board = "\
        [[devices]]\nid = \"a\"\ndriver = \"health-summary-knob\"\n\
        [[devices]]\nid = \"b\"\ndriver = \"health-summary-knob\"\n\
        [[devices]]\nid = \"missing\"\ndriver = \"no-such-driver\"\n";
    let running = start_board(board, vec![entry::<Knob>()], SimBoard::new(), None);
    let client = Client::connect(&running.socket, "health-test").expect("connect");

    wait_health(
        &client,
        "live daemon with 2 running and 1 retrying/failed",
        |h| {
            h == DaemonHealth {
                alive: true,
                total: 3,
                running: 2,
                degraded: 0,
                failed: 1,
                retrying: 1,
                off: 0,
                held: 0,
            }
        },
    );

    // Degrade both running devices.
    LEVEL.store(1, Ordering::Relaxed);
    wait_health(&client, "2 degraded devices", |h| {
        h.alive && h.total == 3 && h.running == 2 && h.degraded == 2 && h.failed == 1
    });

    // Switch one running device off.
    let list = client.list().expect("list");
    let dev_b = list.iter().find(|d| d.name == "b").expect("device b").index;
    client.set_power(dev_b, false).expect("power off b");
    wait_health(&client, "1 running, 1 off, 1 retrying", |h| {
        h == DaemonHealth {
            alive: true,
            total: 3,
            running: 1,
            degraded: 1,
            failed: 1,
            retrying: 1,
            off: 1,
            held: 0,
        }
    });

    // The remaining running device is held by its consumer: counted held, in neither degraded nor
    // failed.
    LEVEL.store(3, Ordering::Relaxed);
    wait_health(&client, "1 held device", |h| {
        h.alive && h.off == 1 && h.held == 1 && h.degraded == 0 && h.failed == 1
    });
    // A client from before held is never sent it: it reads the held device as failed, in its
    // list and in its counts, so it keeps its connection and its list stays readable.
    let held_device = client
        .list()
        .expect("list")
        .into_iter()
        .find(|d| d.health == lemnos_client::DeviceHealth::Held)
        .expect("the held device is listed as held")
        .name;
    let mut older = Older::connect(&running.socket);
    assert_eq!(
        older.health_of(&held_device),
        (health::FAILED, 2, 0),
        "an older client reads held as failed"
    );

    // Fail the remaining running device: failed count rises to 2.
    LEVEL.store(2, Ordering::Relaxed);
    wait_health(&client, "2 failed devices after driver failure", |h| {
        h.alive && h.total == 3 && h.off == 1 && h.failed == 2
    });
}

/// No probe runs on a board without a keep-alive device, so the socket's answer is stamped by the
/// health request itself: a client that keeps its connection past the 5 s answer bound and asks
/// then is told the daemon is alive.
#[test]
fn a_health_request_on_an_old_connection_says_alive_without_a_probe() {
    let board = "[[devices]]\nid = \"a\"\ndriver = \"health-summary-knob\"\n";
    let running = start_board(board, vec![entry::<Knob>()], SimBoard::new(), None);
    let client = Client::connect(&running.socket, "health-old").expect("connect");
    std::thread::sleep(Duration::from_secs(6));
    assert!(client.health().expect("health").alive);
}
