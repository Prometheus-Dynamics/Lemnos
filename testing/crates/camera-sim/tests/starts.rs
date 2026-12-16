//! A synthetic camera's receiver that says frame starts (`SynthSensor::starts`): each frame is told
//! at its start, before it comes, in the buffer and with the sequence the start named, and every
//! `n`th start is abandoned and its frame never published. As rp1-csi2 does from its frame start
//! interrupt. Each test starts its own instance.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Event, Memory, Pace, Sim, StartOrFrame};
use lemnos_client::StartState;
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

#[test]
fn in_real_time_each_frame_is_told_at_its_start_and_every_fourth_start_is_abandoned() {
    let sim = Sim::builder()
        .pace(Pace::Real)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().starts(4))
        .start()
        .unwrap();
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    retry(|| consumer.start()).unwrap();

    // The open starts by sequence, with their buffer; the frames and the abandoned starts seen.
    let mut open: BTreeMap<u64, u32> = BTreeMap::new();
    let mut frames = Vec::new();
    let mut abandoned = Vec::new();
    let until = Instant::now() + WAIT;
    while frames.len() < 12 || abandoned.len() < 2 {
        assert!(
            Instant::now() < until,
            "frames {frames:?}, abandoned {abandoned:?} in {WAIT:?}"
        );
        match consumer.next_or_start(Duration::from_millis(500)).unwrap() {
            StartOrFrame::Started(start) if start.state == StartState::Started => {
                assert!(
                    open.insert(start.sequence, start.buffer).is_none(),
                    "one start per frame: {start:?}"
                );
            }
            StartOrFrame::Started(start) => {
                assert_eq!(
                    open.remove(&start.sequence),
                    Some(start.buffer),
                    "an abandoned start ends one that began, in its buffer: {start:?}"
                );
                abandoned.push(start.sequence);
            }
            StartOrFrame::Frame { buffer, sequence } => {
                // A frame with no start before it is one whose start came before this reader took
                // the stream: only the first may be.
                match open.remove(&sequence) {
                    Some(started) => assert_eq!(started, buffer, "frame {sequence}'s buffer"),
                    None => assert!(
                        frames.is_empty(),
                        "frame {sequence} was not told at its start"
                    ),
                }
                frames.push(sequence);
            }
            StartOrFrame::Nothing => {}
        }
    }
    assert!(
        frames.iter().all(|s| s % 4 != 3),
        "an abandoned frame is never published: {frames:?}"
    );
    assert!(
        abandoned.iter().all(|s| s % 4 == 3),
        "only every fourth start is abandoned: {abandoned:?}"
    );
}

#[test]
fn in_lock_step_a_frame_follows_its_start_at_once_and_a_frame_reader_is_not_held_up() {
    // Lock step moves its clock by frames, and a reader waits for a frame before the next begins:
    // a frame held for an interval would never come. A reader of frames only sees them as before.
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default().starts(0))
        .start()
        .unwrap();
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    retry(|| consumer.start()).unwrap();
    for expected in 0..6u64 {
        let until = Instant::now() + WAIT;
        loop {
            assert!(Instant::now() < until, "frame {expected} within {WAIT:?}");
            match consumer.next(WAIT).unwrap() {
                Event::Frame(frame) => {
                    assert_eq!(frame.id, expected);
                    consumer.release(frame).unwrap();
                    break;
                }
                Event::Idle | Event::Stalled { .. } | Event::Resumed => {}
                Event::Ended => panic!("the stream ended"),
            }
        }
    }
}
