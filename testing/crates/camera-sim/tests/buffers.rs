//! The receiver's frame stream has the buffer count an instance asks for
//! (`SimBuilder::receiver_buffers`), as a board's stream `buffers` setting gives it: the reference
//! camera's and every synthetic camera's, told in `describe`, and frames flow through them. A count
//! the stream can't have is refused at start. Consumer tests use 12 to check hold limits.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Event, Memory, Pace, Sim};
use lemnos_core::Status;

const WAIT: Duration = Duration::from_secs(20);

/// Asks again while a call meets a tick (`TIMED_OUT`).
fn retry<T>(mut f: impl FnMut() -> Result<T, Status>) -> Result<T, Status> {
    let until = Instant::now() + WAIT;
    loop {
        match f() {
            Err(Status::TIMED_OUT) if Instant::now() < until => {}
            other => return other,
        }
    }
}

/// The frame stream's buffer count of device `id`, as `describe` tells it.
fn frames_buffers(sim: &Sim, id: &str) -> u32 {
    let client = sim.consumer().unwrap();
    let client = client.client();
    let entry = client
        .list()
        .unwrap()
        .into_iter()
        .find(|entry| entry.name == id)
        .unwrap_or_else(|| panic!("no device {id}"));
    client
        .describe(entry.index)
        .unwrap()
        .stream_layout("frames")
        .unwrap_or_else(|| panic!("{id} has no frames stream"))
        .buffers
}

/// Reads `count` frames from real-paced camera `camera` (mode 2, the small one), giving each back.
fn frames_flow(sim: &Sim, camera: &str, count: u64) {
    let mut consumer = sim.consumer_of(camera, 2).unwrap();
    retry(|| consumer.start()).unwrap();
    let mut seen = 0;
    let until = Instant::now() + WAIT;
    while seen < count {
        assert!(
            Instant::now() < until,
            "{seen} of {count} frames in {WAIT:?}"
        );
        match consumer.recv(Duration::from_millis(500)).unwrap() {
            Event::Frame(frame) => {
                consumer.release(frame).unwrap();
                seen += 1;
            }
            Event::Ended => panic!("the stream ended"),
            _ => {}
        }
    }
}

#[test]
fn every_synthetic_cameras_receiver_has_the_buffers_asked_for_and_frames_flow() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .receiver_buffers(12)
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
        .unwrap();
    assert_eq!(frames_buffers(&sim, "cam0-receiver"), 12);
    assert_eq!(frames_buffers(&sim, "cam1-receiver"), 12);
    frames_flow(&sim, "cam0", 24);
}

#[test]
fn left_unset_the_receiver_has_the_reference_boards_eight() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .start()
        .unwrap();
    assert_eq!(frames_buffers(&sim, "cam0-receiver"), 8);
}

#[test]
fn the_reference_camera_takes_the_count_too() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .receiver_buffers(4)
        .start()
        .unwrap();
    assert_eq!(frames_buffers(&sim, "cam0-receiver"), 4);
}

#[test]
fn a_count_the_stream_cannot_have_is_refused_at_start() {
    for bad in [0, u32::MAX] {
        let error = Sim::builder()
            .memory(Memory::Memfd)
            .receiver_buffers(bad)
            .synth(SynthSensor::default())
            .start()
            .err()
            .unwrap_or_else(|| panic!("{bad} buffers started"));
        assert!(
            error.contains(&format!("receiver_buffers {bad}")),
            "{bad}: {error}"
        );
    }
}
