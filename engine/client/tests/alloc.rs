//! Steady-state round trips allocate nothing on the client.

mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use common::{FakeHost, StreamHost, StreamScript};
use lemnos_client::{Client, Incoming, Next, Session, Waited};
use lemnos_core::{Result, contract};
use lemnos_linux_stream::LinuxStreams;
use lemnos_measure::test_alloc::{Counting, allocations};
use lemnos_wire::feature;
use lemnos_wire::ring::Layout;

#[contract("example.counter", version = 1)]
pub trait Counter {
    #[method(1)]
    fn add(&mut self, value: u32) -> Result<u32>;
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_thousand_polled_round_trips_allocate_nothing() {
    let host = FakeHost::start();
    let mut session = Session::connect_polled(&host.path, "t").unwrap();
    let handle = session.open("", "example.counter/1").unwrap();
    let args = [1u8; 32];
    let round_trip = |session: &mut Session| {
        let id = session.send_call(&handle, 1, &args, 64).unwrap();
        let mut answered = false;
        while !answered {
            session.poll(&mut |incoming| {
                if let Incoming::Reply { id: got, .. } = incoming {
                    answered = got == id;
                }
            });
        }
    };
    // The first trips grow the buffers to their working size.
    for _ in 0..10 {
        round_trip(&mut session);
    }
    let ((), count) = allocations(|| {
        for _ in 0..1000 {
            round_trip(&mut session);
        }
    });
    assert_eq!(count, 0);
}

#[test]
fn a_thousand_blocking_calls_allocate_nothing() {
    let host = FakeHost::start();
    let mut session = Session::connect(&host.path, "t").unwrap();
    let mut handle = session.open("", "example.counter/1").unwrap();
    let args = [2u8; 16];
    let mut reply = [0u8; 64];
    for _ in 0..10 {
        session.call(&mut handle, 1, &args, &mut reply).unwrap();
    }
    let ((), count) = allocations(|| {
        for _ in 0..1000 {
            session.call(&mut handle, 1, &args, &mut reply).unwrap();
        }
    });
    assert_eq!(count, 0);
}

/// A typed client's layout check runs once, when it opens: the calls after it are the same as
/// the untyped ones, with nothing added per call.
#[test]
fn after_a_typed_open_a_thousand_calls_allocate_nothing() {
    let host = FakeHost::start();
    *host.control.provides.lock().unwrap() = Some(&[<dyn Counter as lemnos_core::Contract>::INFO]);
    let client = Client::connect(&host.path, "t").unwrap();
    let mut counter = client.open::<dyn Counter>("").unwrap();
    for _ in 0..10 {
        counter.add(2).unwrap();
    }
    let ((), count) = allocations(|| {
        for _ in 0..1000 {
            counter.add(2).unwrap();
        }
    });
    assert_eq!(count, 0);
}

#[test]
fn waiting_for_starts_and_their_frames_allocates_nothing() {
    let layout = Layout::new(2, 128, 1, 8).unwrap();
    let (mut host, fds) = StreamHost::make(layout, &[], true);
    let fake = FakeHost::start();
    fake.control.features.store(
        feature::SHARED_RINGS | feature::FRAME_STARTS,
        Ordering::SeqCst,
    );
    *fake.control.stream.lock().unwrap() = Some(StreamScript {
        layout,
        claimed: 8,
        fds,
    });
    let mut session = Session::connect(&fake.path, "t").unwrap();
    let mut stream = session.open_stream(1, "s", Arc::new(LinuxStreams)).unwrap();
    let wait = Duration::from_secs(2);
    let mut frame = |sequence: u64| {
        // The start, then its frame in the buffer it named: the reader is given them in turn.
        let buffer = (sequence % 2) as u32;
        host.push_start(buffer, sequence, sequence, 1);
        assert_eq!(host.push_next(1, 16, sequence), Some(buffer));
        host.ring();
        let Waited::Started(start) = stream.next_or_start(wait).unwrap() else {
            panic!("the start first");
        };
        assert_eq!((start.buffer, start.sequence), (buffer, sequence));
        let Waited::Next(Next::Frame(got)) = stream.next_or_start(wait).unwrap() else {
            panic!("then the frame");
        };
        assert_eq!(got.sequence(), sequence);
        stream.release(got).unwrap();
    };
    for sequence in 0..10 {
        frame(sequence);
    }
    let ((), count) = allocations(|| {
        for sequence in 10..1000 {
            frame(sequence);
        }
    });
    assert_eq!(count, 0);
}
