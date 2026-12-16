//! A frame start reaches only a consumer that agreed to starts (the wire's `FRAME_STARTS`, which
//! lemnosd passes to `Host::stream_attach_with`). One that didn't gets no start record and no wake
//! for a start: it wakes once per frame.

mod test_options;

use std::sync::Arc;
use std::time::Duration;

use lemnos_core::CallerId;
use lemnos_fake_devices::FakeCounter;
use lemnos_hal::StreamEndpoint;
use lemnos_hal::blocks::{StartState, StreamFrame, StreamStart};
use lemnos_host::board::parse;
use lemnos_host::{Host, entry};
use lemnos_sim::SimBoard;
use lemnos_wire::ring::fds;
use shm_ring_doorbell::Doorbell;

const CONSUMER: CallerId = CallerId(7);

const BOARD: &str = "
[[devices]]
id = \"a\"
driver = \"fake-counter\"
[devices.streams.frames]
buffers = 4
buffer_bytes = 64
";

fn start() -> Host {
    let text =
        format!("format = \"lemnos.board\"\nschema_version = 1\n[board]\nid = \"t\"\n{BOARD}");
    let sim = SimBoard::new();
    let clock = sim.clock();
    Host::start(
        &parse(&text).unwrap(),
        &[entry::<FakeCounter>()],
        Box::new(sim),
        Arc::new(clock),
        test_options::options(),
    )
    .unwrap()
}

/// What a consumer attached with `starts` sees of one start and its frame: the start records on
/// its ring, whether the start woke it, and whether the frame did.
struct Seen {
    records: usize,
    woken_by_start: bool,
    woken_by_frame: bool,
    frames: usize,
}

fn one_start_and_its_frame(starts: bool) -> Seen {
    let host = start();
    let mut producer = host.stream_producer(0, "frames").unwrap();
    let lease = host
        .stream_attach_with(0, "frames", CONSUMER, None, starts)
        .unwrap();
    let mut door = Doorbell::attach(
        lease.descriptors[fds::BELL].try_clone().unwrap(),
        lease.descriptors[fds::BELL_PAGE].try_clone().unwrap(),
    )
    .unwrap();
    let watcher = door.watcher().unwrap();
    let mut consumer = lease.consumer().unwrap();
    let buffer = producer.next_buffer().unwrap().unwrap();

    // Asleep, as a reader waiting for its next frame is: the start comes.
    door.arm();
    producer
        .publish_start(StreamStart {
            buffer,
            sequence: 0,
            start_ns: 1_000,
            state: StartState::Started,
        })
        .unwrap();
    let woken_by_start = watcher.wait(Some(Duration::ZERO)).unwrap();
    door.disarm();
    let mut records = 0;
    if let Some(reader) = consumer.starts_mut() {
        while reader.next_record().is_some() {
            records += 1;
        }
    }

    // Asleep again: the frame comes.
    door.arm();
    producer
        .publish(StreamFrame {
            buffer,
            bytes: 64,
            sequence: 0,
            identity: 0,
            timestamp_ns: 1_000,
            end_ns: 0,
        })
        .unwrap();
    let woken_by_frame = watcher.wait(Some(Duration::ZERO)).unwrap();
    door.disarm();
    let mut frames = 0;
    while let Some(entry) = consumer.pop_entry().unwrap() {
        if let Some(frame) = entry.frame() {
            frames += 1;
            assert!(consumer.release(frame.buffer));
        }
    }
    Seen {
        records,
        woken_by_start,
        woken_by_frame,
        frames,
    }
}

#[test]
fn a_consumer_that_agreed_to_starts_is_told_a_start_and_woken_by_it() {
    let seen = one_start_and_its_frame(true);
    assert_eq!(seen.records, 1, "the start is on the ring");
    assert!(
        seen.woken_by_start,
        "a start wakes a reader asleep for its frame"
    );
    assert!(seen.woken_by_frame);
    assert_eq!(seen.frames, 1);
}

#[test]
fn a_consumer_that_did_not_agree_to_starts_gets_no_record_and_wakes_once_per_frame() {
    let seen = one_start_and_its_frame(false);
    assert_eq!(
        seen.records, 0,
        "no start record for a consumer that didn't ask"
    );
    assert!(!seen.woken_by_start, "no wake for a start");
    assert!(seen.woken_by_frame, "the frame wakes it, once");
    assert_eq!(seen.frames, 1);
}
