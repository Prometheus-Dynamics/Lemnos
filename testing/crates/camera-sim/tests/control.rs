//! `sim.camera/1` over an instance's socket (`lemnos_camera_sim::control`): a test in another
//! process drives the switches the in-process `Sim` has, each camera on its own. Every call here
//! goes through the daemon's socket. Each test starts its own instance.

use std::time::{Duration, Instant};

use lemnos_camera_sim::synth::{BLACK, SynthSensor};
use lemnos_camera_sim::{Consumer, Event, Memory, Pace, Sim};
use lemnos_client::{Client, DeviceHealth, RemoteCaller};
use lemnos_contract_camera_sensor::{CameraSensor, Controls};
use lemnos_contract_sim_camera::{
    LAW_BLACK64, MAX_LATCH_WAIT_MS, Pace as WirePace, SensorFault, SimCamera, read_log,
};
use lemnos_core::{Bound, Status};

const WAIT: Duration = Duration::from_secs(10);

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

fn two_cameras(pace: Pace) -> Sim {
    Sim::builder()
        .pace(pace)
        .memory(Memory::Memfd)
        .synth(SynthSensor::default())
        .synth(SynthSensor::default())
        .start()
        .unwrap()
}

fn control(sim: &Sim) -> (Client, Bound<dyn SimCamera, RemoteCaller>) {
    let client = Client::connect(sim.socket(), "control-test").unwrap();
    client.set_timeout(Duration::from_secs(30));
    let control = client.open::<dyn SimCamera>("sim-control").unwrap();
    (client, control)
}

fn health(client: &Client, device: &str) -> DeviceHealth {
    let list = client.list().unwrap();
    list.iter().find(|d| d.name == device).unwrap().health
}

/// Waits until `device` has `want` health, as the host's tick reads it.
fn wait_health(client: &Client, device: &str, want: DeviceHealth) {
    let until = Instant::now() + WAIT;
    while health(client, device) != want {
        assert!(Instant::now() < until, "{device} never became {want:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The next frame's id, given back at once. `None` when `timeout` passes with none.
fn frame(consumer: &mut Consumer, timeout: Duration) -> Option<u64> {
    let until = Instant::now() + timeout;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        match consumer.recv(left).unwrap() {
            Event::Frame(f) => {
                let id = f.id;
                consumer.release(f).unwrap();
                return Some(id);
            }
            Event::Ended => panic!("the stream ended"),
            Event::Idle | Event::Stalled { .. } | Event::Resumed => {}
        }
    }
}

#[test]
fn info_names_the_cameras_the_pace_and_the_law_and_a_camera_past_the_last_is_not_found() {
    let sim = two_cameras(Pace::Lockstep);
    let (_client, mut control) = control(&sim);
    let info = control.info().unwrap();
    assert_eq!(info.cameras, 2);
    assert_eq!(info.pace, WirePace::Lockstep);
    assert_eq!(info.law, LAW_BLACK64);
    assert_eq!(info.black, BLACK);
    assert_eq!(info.sensitivity_milli, [900, 1000, 800]);
    assert!(!info.dma_buf);
    assert_eq!(control.writes(2), Err(Status::NOT_FOUND));
    assert_eq!(control.pause(2, true), Err(Status::NOT_FOUND));
    // The host's clock: no advancing it.
    assert_eq!(control.advance_to(1), Err(Status::FAILED_PRECONDITION));
    assert!(control.now().unwrap() > 0);
}

#[test]
fn the_pace_is_set_before_a_stream_and_refused_while_one_runs() {
    let sim = two_cameras(Pace::Lockstep);
    let (_client, mut control) = control(&sim);
    control.set_pace(WirePace::Free).unwrap();
    assert_eq!(control.info().unwrap().pace, WirePace::Free);
    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    retry(|| consumer.start()).unwrap();
    assert_eq!(control.set_pace(WirePace::Real), Err(Status::BUSY));
    assert_eq!(control.grant(0), Err(Status::FAILED_PRECONDITION));
}

/// Each camera's grants are its own: a grant on cam0 makes a cam0 frame and none on cam1, and
/// `latched` answers the codes a frame began with.
#[test]
fn grants_are_per_camera_and_latched_reads_the_codes_a_frame_began_with() {
    let sim = two_cameras(Pace::Lockstep);
    let (_client, mut control) = control(&sim);
    let mut cam0 = sim.consumer_of("cam0", 0).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    retry(|| cam0.start()).unwrap();
    retry(|| cam1.start()).unwrap();
    assert_eq!(control.grant(0), Ok(0));
    assert_eq!(control.grant(0), Ok(1));
    let codes = retry(|| control.latched(0, 1, MAX_LATCH_WAIT_MS)).unwrap();
    assert_eq!(control.frame_codes(0, 1), Ok(Some(codes)));
    assert_eq!(frame(&mut cam0, WAIT), Some(0));
    assert_eq!(frame(&mut cam0, WAIT), Some(1));
    // cam1 was granted nothing: no frame begun.
    assert_eq!(control.latched(1, 0, 50), Err(Status::TIMED_OUT));
    assert_eq!(frame(&mut cam1, Duration::from_millis(100)), None);
    assert_eq!(control.grant(1), Ok(0));
    retry(|| control.latched(1, 0, MAX_LATCH_WAIT_MS)).unwrap();
    assert_eq!(frame(&mut cam1, WAIT), Some(0));
    // A frame that has passed out of the 16 kept can never be answered: `NOT_FOUND`.
    for _ in 0..18 {
        control.grant(0).unwrap();
    }
    retry(|| control.latched(0, 19, MAX_LATCH_WAIT_MS)).unwrap();
    assert_eq!(control.frame_codes(0, 0), Ok(None));
    assert_eq!(control.latched(0, 0, 50), Err(Status::NOT_FOUND));
    // A wait past the host's call deadline is refused, not taken.
    assert_eq!(
        control.latched(0, 9, MAX_LATCH_WAIT_MS + 1),
        Err(Status::INVALID_ARGUMENT)
    );
}

/// A value set before the stream starts is in force on frame 0, whatever its delay.
#[test]
fn a_value_set_before_the_stream_starts_is_in_force_on_frame_0() {
    let sim = two_cameras(Pace::Lockstep);
    let (_client, mut control) = control(&sim);
    let mut cam0 = sim.consumer_of("cam0", 0).unwrap();
    let sensor = cam0.sensor().unwrap();
    retry(|| {
        sensor.set_controls(Controls {
            exposure: Some(800),
            analogue_gain: Some(32),
            frame_length: Some(1000),
            ..Controls::default()
        })
    })
    .unwrap();
    retry(|| cam0.start()).unwrap();
    assert_eq!(control.grant(0), Ok(0));
    let codes = retry(|| control.latched(0, 0, MAX_LATCH_WAIT_MS)).unwrap();
    assert_eq!(
        (codes.exposure, codes.analogue_gain, codes.frame_length),
        (800, 32, 1000)
    );
    let written = control.last_written(0).unwrap();
    assert_eq!(
        (
            written.exposure,
            written.analogue_gain,
            written.frame_length
        ),
        (Some(800), Some(32), Some(1000))
    );
    assert_eq!(control.writes(0), Ok(1));
    assert_eq!(control.writes(1), Ok(0));
}

/// A `Failed` sensor is health the host's tick reads: the sensor reads `Failed`, its frames stop
/// and its stream stays attached; cleared, it reads healthy again and the frames go on. The other
/// camera is untouched throughout.
#[test]
fn a_failed_sensor_is_health_through_the_tick_and_its_stream_stays_attached() {
    let sim = two_cameras(Pace::Demand);
    let (client, mut control) = control(&sim);
    let mut cam0 = sim.consumer_of("cam0", 0).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    retry(|| cam0.start()).unwrap();
    retry(|| cam1.start()).unwrap();
    let before = frame(&mut cam0, WAIT).expect("a frame");
    control.sensor_fault(0, SensorFault::Failed).unwrap();
    wait_health(&client, "cam0-sensor", DeviceHealth::Failed);
    assert_eq!(health(&client, "cam1-sensor"), DeviceHealth::Ok);
    // Frames already made may still be read; then none while it fails.
    while frame(&mut cam0, Duration::from_millis(100)).is_some() {}
    assert!(frame(&mut cam1, WAIT).is_some(), "cam1 stopped with cam0");
    assert_eq!(cam0.sensor().unwrap().set_test_pattern(0), Err(Status::IO));
    control.sensor_fault(0, SensorFault::None).unwrap();
    wait_health(&client, "cam0-sensor", DeviceHealth::Ok);
    let after = frame(&mut cam0, WAIT).expect("frames go on after the fault clears");
    assert!(after > before, "{after} after {before}");
}

/// The frame `stalled_from` answers stays through a resume and a receiver's stop and start, and a
/// new pause forgets it.
#[test]
fn stalled_from_stays_until_the_next_pause_and_a_pause_is_one_cameras() {
    let sim = two_cameras(Pace::Demand);
    let (_client, mut control) = control(&sim);
    let mut cam0 = sim.consumer_of("cam0", 0).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    retry(|| cam0.start()).unwrap();
    retry(|| cam1.start()).unwrap();
    frame(&mut cam0, WAIT).expect("a frame");
    control.pause(0, true).unwrap();
    let until = Instant::now() + WAIT;
    let stalled = loop {
        if let Some(at) = control.stalled_from(0).unwrap() {
            break at;
        }
        assert!(Instant::now() < until, "no frame left unmade while paused");
        std::thread::sleep(Duration::from_millis(2));
    };
    // Frames made before the pause may still be read; none at or past the stall.
    while let Some(id) = frame(&mut cam0, Duration::from_millis(100)) {
        assert!(id < stalled, "frame {id} at or past the stall {stalled}");
    }
    assert!(frame(&mut cam1, WAIT).is_some(), "cam1 paused with cam0");
    assert_eq!(control.stalled_from(1), Ok(None));
    control.pause(0, false).unwrap();
    frame(&mut cam0, WAIT).expect("frames after the resume");
    assert_eq!(control.stalled_from(0), Ok(Some(stalled)));
    control.pause(0, true).unwrap();
    // The pause clears the stall, but the producer runs on and may already have left a frame unmade
    // under the new pause: that is a new stall, past the last. The last one again is the failure.
    let again = control.stalled_from(0).unwrap();
    assert!(
        again.is_none_or(|at| at > stalled),
        "a new pause forgets the last: {again:?} after the stall at {stalled}"
    );
}

/// The log has the sensor and receiver calls in the order they came, and taking it empties it.
#[test]
fn the_call_log_is_in_arrival_order_and_taking_it_empties_it() {
    let sim = two_cameras(Pace::Lockstep);
    let (_client, mut control) = control(&sim);
    let mut buffer = [0u8; 1 << 14];
    let _ = control.take_log(&mut buffer).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    retry(|| cam1.start()).unwrap();
    let n = control.take_log(&mut buffer).unwrap();
    let calls: Vec<(String, String)> = read_log(&buffer[..n])
        .map(|r| {
            let r = r.unwrap();
            (r.device.to_string(), r.method.to_string())
        })
        .collect();
    let at = |device: &str, method: &str| {
        calls
            .iter()
            .position(|(d, m)| d == device && m == method)
            .unwrap_or_else(|| panic!("no {device} {method} in {calls:?}"))
    };
    assert!(at("cam1-sensor", "select_mode") < at("cam1-receiver", "configure"));
    assert!(at("cam1-receiver", "configure") < at("cam1-receiver", "start"));
    assert!(at("cam1-receiver", "start") < at("cam1-sensor", "start"));
    assert!(
        calls.iter().all(|(d, _)| d.starts_with("cam1-")),
        "{calls:?}"
    );
    assert_eq!(control.take_log(&mut buffer), Ok(0));
    // A buffer too small for the first record keeps the log.
    cam1.sensor().unwrap().selected().unwrap();
    assert_eq!(
        control.take_log(&mut buffer[..4]),
        Err(Status::BUFFER_TOO_SMALL)
    );
    assert!(control.take_log(&mut buffer).unwrap() > 0);
}

/// The receiver's switches reach the host: refused starts are `IO` and the next start succeeds;
/// a gone receiver reads `Failed`/gone in the host's list.
#[test]
fn fail_starts_refuse_with_io_and_a_gone_receiver_reaches_the_host() {
    let sim = two_cameras(Pace::Lockstep);
    let (client, mut control) = control(&sim);
    control.fail_starts(1, 1).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    assert_eq!(cam1.start(), Err(Status::IO));
    retry(|| cam1.start()).unwrap();
    control.receiver_gone(0).unwrap();
    let until = Instant::now() + WAIT;
    loop {
        let list = client.list().unwrap();
        let cam0 = list.iter().find(|d| d.name == "cam0-receiver").unwrap();
        if cam0.reason.contains("the receiver is gone") {
            break;
        }
        assert!(Instant::now() < until, "cam0-receiver never went: {cam0:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
    let list = client.list().unwrap();
    let cam1 = list.iter().find(|d| d.name == "cam1-receiver").unwrap();
    assert!(cam1.reason.is_empty(), "{cam1:?}");
}

/// `hold` through the contract: the held camera's receiver lists held and makes no frames, the
/// other camera goes on, and once let go the held one makes frames again.
#[test]
fn a_held_receiver_lists_held_stops_its_frames_and_is_one_cameras() {
    let sim = two_cameras(Pace::Demand);
    let (client, mut control) = control(&sim);
    let mut cam0 = sim.consumer_of("cam0", 0).unwrap();
    let mut cam1 = sim.consumer_of("cam1", 0).unwrap();
    retry(|| cam0.start()).unwrap();
    retry(|| cam1.start()).unwrap();
    let before = frame(&mut cam0, WAIT).expect("a frame");
    control.hold(0, true).unwrap();
    wait_health(&client, "cam0-receiver", DeviceHealth::Held);
    assert_eq!(health(&client, "cam1-receiver"), DeviceHealth::Ok);
    // Frames made before the hold may still be read; then none while it holds.
    while frame(&mut cam0, Duration::from_millis(100)).is_some() {}
    assert!(frame(&mut cam1, WAIT).is_some(), "cam1 was held with cam0");
    assert!(
        control.stalled_from(0).unwrap().is_some(),
        "a frame was left unmade"
    );
    control.hold(0, false).unwrap();
    wait_health(&client, "cam0-receiver", DeviceHealth::Ok);
    let after = frame(&mut cam0, WAIT).expect("frames go on once let go");
    assert!(after > before, "{after} after {before}");
}
