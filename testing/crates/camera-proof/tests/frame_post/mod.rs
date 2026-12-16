//! Frame-addressed posts against a starved caller, in process on the simulated clock.
//!
//! A free-running board (a frame every 10 ms, each write 3 ms, delays of 2) and a caller whose value
//! for frame `F` is ready 2 ms into frame `F - 3`, and which is then held off the CPU for 16 ms, so it
//! next runs 8 ms into frame `F - 2`, the frame a write must be in to show on `F`.
//!
//! Before: the caller holds the value itself and posts it with `post_values_at` when it next runs.
//! The write starts 8 ms into `F - 2` and ends in `F - 1`, so the value shows on `F + 1`. After: the
//! caller posts it with `post_values_for(F)` when it is ready, the driver holds it and writes it in
//! `F - 2` on its own tick, and the value shows on `F`. A driver that writes a frame-addressed post
//! when it is made (`frame_post_at_once`, a negative control) shows it on `F - 1`, and fails.

use super::sim;

use std::time::Duration;

use lemnos_camera_proof::{Bus, Frames, HostBus, Options, assemble};
use lemnos_contract_camera_receiver::{CameraReceiver, MAX_EMBEDDED_STREAM_NAME};
use lemnos_contract_camera_sensor::{Controls, FrameValues};

const BOARD: &str = "free_running = true, period_us = 10000, write_us = 3000, \
    exposure_delay = 2, gain_delay = 2, frame_length_delay = 2, embedded = true";
const PERIOD_NS: u64 = 10_000_000;
/// When the caller's value is ready, into its frame.
const READY_NS: u64 = 2_000_000;
/// How long the caller is then held off the CPU.
const STARVED_NS: u64 = 16_000_000;
/// The exposure posted, which no frame shows before it lands.
const POSTED: u32 = 777;

/// Every frame's shown exposure and gain, by sequence.
struct Run {
    shown: Vec<Option<(u32, u32)>>,
}

impl Run {
    /// Advances the clock to `until_ns` a millisecond at a time, as the host's own loop would,
    /// reading every embedded buffer and releasing every frame on the way.
    fn run_to(
        &mut self,
        bus: &HostBus,
        embedded: &mut dyn Frames,
        frames: &mut dyn Frames,
        until_ns: u64,
    ) {
        while bus.now_ns() < until_ns {
            let step = (until_ns - bus.now_ns()).min(1_000_000);
            bus.advance(Duration::from_nanos(step));
            while let Some(frame) = embedded.pop().unwrap() {
                let mut bytes = [0u8; sim::EMBEDDED_BYTES];
                embedded
                    .read(&frame, &mut bytes[..frame.bytes as usize])
                    .unwrap();
                let seen = sim::decode_embedded(&bytes).expect("the sim's layout");
                let at = frame.sequence as usize;
                if self.shown.len() <= at {
                    self.shown.resize(at + 1, None);
                }
                self.shown[at] = Some((seen.exposure, seen.gain));
                embedded.release(frame).unwrap();
            }
            while let Some(frame) = frames.pop().unwrap() {
                frames.release(frame).unwrap();
            }
        }
    }
}

fn exposure(value: u32) -> FrameValues {
    FrameValues {
        identity: u64::from(value),
        controls: Controls {
            exposure: Some(value),
            analogue_gain: None,
            digital_gain: None,
            frame_length: None,
        },
    }
}

/// How the caller posts its value for frame `F`.
#[derive(Clone, Copy)]
enum Caller {
    /// Holds it and posts it with `post_values_at` once frame `F - 2` is in progress.
    HoldsIt,
    /// Posts it with `post_values_for(F)` as soon as it is ready.
    AddressesIt,
}

/// What one run found: the target frame, the frame the post answered, the frame `applied_landing`
/// answered once the value was written, and the first frame whose embedded data shows the value.
struct Found {
    target: u64,
    answered: u64,
    applied: u64,
    shown_on: u64,
}

fn starved_caller(config: &str, caller: Caller) -> Found {
    let mut run = Run { shown: Vec::new() };
    let bus = sim::bus(&sim::board_with(Some("csi0"), config, true));
    let mut camera = assemble(&bus, &Options::default()).unwrap();
    camera.start().unwrap();
    let mut receiver = bus.open::<dyn CameraReceiver>(camera.receiver()).unwrap();
    let mut name = [0u8; MAX_EMBEDDED_STREAM_NAME];
    let len = receiver.embedded_stream(&mut name).unwrap();
    let embedded_name = std::str::from_utf8(&name[..len]).unwrap().to_owned();
    let mut embedded = bus.open_frames(camera.receiver(), &embedded_name).unwrap();
    let mut frames = bus.open_frames(camera.receiver(), camera.stream()).unwrap();
    let start = bus.now_ns();
    run.run_to(&bus, &mut *embedded, &mut *frames, start + 50_000_000);

    // The frame after the one in progress is `c`, and starts a period after it (no frame length
    // is posted). The target is `c + 3`: its value is ready 2 ms into `c` (frame `F - 3`), and the
    // caller next runs 8 ms into `c + 1` (frame `F - 2`).
    let starts = camera.frame_starts().unwrap().expect("frames are counted");
    let c = starts.count;
    let target = c + 3;
    let ready_at = starts.latest_ns + PERIOD_NS + READY_NS;
    let runs_again_at = ready_at + STARVED_NS;
    run.run_to(&bus, &mut *embedded, &mut *frames, ready_at);
    let landing = match caller {
        Caller::AddressesIt => {
            let landing = camera
                .post_values_for(target, exposure(POSTED))
                .expect("a post for a frame two frames on is held");
            run.run_to(&bus, &mut *embedded, &mut *frames, runs_again_at);
            landing
        }
        Caller::HoldsIt => {
            run.run_to(&bus, &mut *embedded, &mut *frames, runs_again_at);
            let now = camera.frame_starts().unwrap().unwrap();
            assert_eq!(now.count - 1, target - 2, "the caller runs in frame F - 2");
            camera.post_values_at(exposure(POSTED)).unwrap()
        }
    };
    // Let the value land and its frame be published.
    let until = runs_again_at + 6 * PERIOD_NS;
    run.run_to(&bus, &mut *embedded, &mut *frames, until);
    let applied = camera
        .applied_landing()
        .unwrap()
        .expect("the value was written");
    assert_eq!(applied.values, exposure(POSTED));
    camera.stop().unwrap();
    let shown_on = run
        .shown
        .iter()
        .position(|shown| shown.map(|s| s.0) == Some(POSTED))
        .expect("a frame shows the posted value") as u64;
    Found {
        target,
        answered: landing.exposure.expect("exposure was posted"),
        applied: applied.landing.exposure.expect("exposure was posted"),
        shown_on,
    }
}

#[test]
fn a_starved_caller_that_holds_its_value_lands_it_a_frame_late() {
    let _serial = sim::serial();
    let found = starved_caller(BOARD, Caller::HoldsIt);
    assert_eq!(
        found.shown_on,
        found.target + 1,
        "the write crossed a frame start"
    );
    assert_eq!(
        found.answered, found.shown_on,
        "the answer names the frame it shows on"
    );
    assert_eq!(found.applied, found.shown_on);
}

#[test]
fn a_frame_addressed_post_lands_on_its_frame_however_late_the_caller_then_runs() {
    let _serial = sim::serial();
    let found = starved_caller(BOARD, Caller::AddressesIt);
    assert_eq!(found.shown_on, found.target, "the driver wrote it in F - 2");
    assert_eq!(found.answered, found.target, "the answer names its frame");
    assert_eq!(
        found.applied, found.target,
        "applied_landing agrees with the frame"
    );
}

#[test]
fn a_driver_that_writes_a_frame_addressed_post_at_once_fails_the_check() {
    let _serial = sim::serial();
    let found = starved_caller(
        &format!("{BOARD}, frame_post_at_once = true"),
        Caller::AddressesIt,
    );
    assert_eq!(
        found.shown_on,
        found.target - 1,
        "written in F - 3, it shows on F - 1"
    );
    assert_ne!(
        found.shown_on, found.target,
        "the check the fix passes must fail here"
    );
}

/// A board whose exposure and gain have unequal delays (2 and 1).
const UNEQUAL: &str = "free_running = true, period_us = 10000, write_us = 3000, \
    exposure_delay = 2, gain_delay = 1, frame_length_delay = 2, embedded = true";
/// The gain code posted with the exposure, which no frame shows before it lands.
const POSTED_GAIN: u32 = 99;

/// An exposure post and a gain post for the same frame, made one after the other well ahead of it,
/// on a board whose delays differ: each is written in its own write frame, and both show on `F`.
#[test]
fn an_exposure_and_a_gain_for_one_frame_with_unequal_delays_both_land_on_it() {
    let _serial = sim::serial();
    let mut run = Run { shown: Vec::new() };
    let bus = sim::bus(&sim::board_with(Some("csi0"), UNEQUAL, true));
    let mut camera = assemble(&bus, &Options::default()).unwrap();
    camera.start().unwrap();
    let mut receiver = bus.open::<dyn CameraReceiver>(camera.receiver()).unwrap();
    let mut name = [0u8; MAX_EMBEDDED_STREAM_NAME];
    let len = receiver.embedded_stream(&mut name).unwrap();
    let embedded_name = std::str::from_utf8(&name[..len]).unwrap().to_owned();
    let mut embedded = bus.open_frames(camera.receiver(), &embedded_name).unwrap();
    let mut frames = bus.open_frames(camera.receiver(), camera.stream()).unwrap();
    let start = bus.now_ns();
    run.run_to(&bus, &mut *embedded, &mut *frames, start + 50_000_000);
    let starts = camera.frame_starts().unwrap().expect("frames are counted");
    let c = starts.count;
    let target = c + 3;
    run.run_to(
        &bus,
        &mut *embedded,
        &mut *frames,
        starts.latest_ns + PERIOD_NS + READY_NS,
    );
    let gain = FrameValues {
        identity: 2,
        controls: Controls {
            exposure: None,
            analogue_gain: Some(POSTED_GAIN),
            digital_gain: None,
            frame_length: None,
        },
    };
    let exposure_landing = camera.post_values_for(target, exposure(POSTED)).unwrap();
    let gain_landing = camera.post_values_for(target, gain).unwrap();
    assert_eq!(exposure_landing.exposure, Some(target));
    assert_eq!(gain_landing.analogue_gain, Some(target));
    let until = bus.now_ns() + 8 * PERIOD_NS;
    run.run_to(&bus, &mut *embedded, &mut *frames, until);
    camera.stop().unwrap();
    let first = |pick: fn((u32, u32)) -> u32, value: u32| {
        run.shown
            .iter()
            .position(|shown| shown.map(pick) == Some(value))
            .map(|at| at as u64)
    };
    assert_eq!(
        first(|s| s.0, POSTED),
        Some(target),
        "the exposure shows on F"
    );
    assert_eq!(
        first(|s| s.1, POSTED_GAIN),
        Some(target),
        "the gain shows on F, written in F - 1"
    );
}
