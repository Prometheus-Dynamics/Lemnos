//! A stream stall writes one stall record (`LEMNOSD_DIAGNOSTICS`): the device, whose stall it is,
//! the reason, and the driver's own figures, read when the host made the edge. Its own test binary:
//! the host's stall log is set once per process.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lemnos_core::{Config, Figures, Health, Lifecycle, Result, StreamHandle, contract, driver};
use lemnos_host::board::parse;
use lemnos_host::{Host, Options, entry};
use lemnos_scratch::Scratch;
use lemnos_sim::SimBoard;

/// Whether the driver reports itself failed because its consumer holds every buffer.
static HELD: AtomicBool = AtomicBool::new(false);

#[contract("example.held", version = 1)]
pub trait HeldKnob {
    #[method(1)]
    fn ping(&mut self) -> Result<u32>;
}

/// A device with a stream that reports a consumer's hold while the test says so.
#[driver("held-knob", provides = [HeldKnob])]
pub struct Knob {
    #[needs(free)]
    frames: StreamHandle,
}

impl Lifecycle for Knob {
    type Needs = KnobNeeds;
    const TICKS: bool = true;

    fn start(needs: KnobNeeds, _: &Config<'_>) -> Result<Self> {
        Ok(Self {
            frames: needs.frames,
        })
    }

    fn tick(&mut self, now_ns: u64) -> Option<u64> {
        Some(now_ns + 1_000_000)
    }

    fn health(&self) -> Health {
        if HELD.load(Ordering::Relaxed) {
            Health::Held("the consumer holds every buffer")
        } else {
            Health::Ok
        }
    }

    fn diagnostics(&self) -> Figures {
        Figures::NONE.with("consumer_held", 4).with("frames", 120)
    }
}

impl HeldKnob for Knob {
    fn ping(&mut self) -> Result<u32> {
        let _ = &self.frames;
        Ok(1)
    }
}

const BOARD: &str = "format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n\
    [[devices]]\nid = \"cam\"\ndriver = \"held-knob\"\n\
    [devices.streams.frames]\nbuffers = 2\nbuffer_bytes = 16\n";

/// Fails without the host's stall log: no record was written.
#[test]
fn a_stall_held_by_the_consumer_writes_one_record_naming_it_with_the_drivers_figures() {
    let dir = Scratch::new("stall-record");
    let (records, writer) = lemnosd::stall_record::start(dir.path(), None).unwrap();
    lemnos_host::set_stall_log(records);
    let sim = SimBoard::new();
    let clock = sim.clock();
    let host = Arc::new(
        Host::start(
            &parse(BOARD).unwrap(),
            &[entry::<Knob>()],
            Box::new(sim),
            Arc::new(clock.clone()),
            Options::default(),
        )
        .unwrap(),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let written = {
        let (host, stop) = (Arc::clone(&host), Arc::clone(&stop));
        std::thread::spawn(move || {
            lemnosd::stall_record::run(&writer, &host, &|| stop.load(Ordering::Relaxed));
        })
    };
    HELD.store(true, Ordering::Relaxed);
    clock.advance(Duration::from_millis(2));
    host.tick();

    let deadline = Instant::now() + Duration::from_secs(10);
    let path = loop {
        let found = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .find(|entry| entry.file_name().to_string_lossy().starts_with("stall-"));
        if let Some(entry) = found {
            let name = entry.file_name().into_string().unwrap();
            assert!(name.ends_with("-cam.txt"), "{name}");
            break entry.path();
        }
        assert!(Instant::now() < deadline, "no stall record was written");
        std::thread::sleep(Duration::from_millis(20));
    };
    stop.store(true, Ordering::Relaxed);
    written.join().unwrap();
    // Read once its writer has ended: the file is there before all of it is.
    let record = std::fs::read_to_string(path).unwrap();
    for line in [
        "device: cam (index 0)",
        "whose: the consumer's",
        "reason: the consumer holds every buffer",
        "driver: consumer_held 4, frames 120",
        "threads:",
    ] {
        assert!(
            record.contains(line),
            "{line:?} is not in the record:\n{record}"
        );
    }
}
