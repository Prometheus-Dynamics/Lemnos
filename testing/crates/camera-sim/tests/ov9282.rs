//! End-to-end camera-sim check for the `ov9282` monochrome global-shutter sensor driver.

use std::time::Duration;

use lemnos_camera_sim::{Event, Pace, Sim};
use lemnos_client::Client;
use lemnos_contract_camera_receiver::BayerOrder;
use lemnos_contract_camera_sensor::{CameraSensor, Controls, FrameValues};
use lemnos_core::Status;

/// The frames come one at a time, as this test grants them, so a loaded machine can leave the sensor
/// silent past its own bound. The driver then restarts it and says `BUSY`, as it must. That run says
/// nothing of what is tested here, and is made again, a few times at most.
#[test]
fn ov9282_binds_reports_mono_streams_and_latches_posted_values() {
    let answer = (0..5)
        .map(|_| run())
        .find(|answer| *answer != Err(Status::BUSY));
    assert_eq!(answer, Some(Ok(())), "None: BUSY each time");
}

/// One run; `Err` is what a posted value or a flip was refused with.
fn run() -> Result<(), Status> {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .sensor_driver("ov9282")
        .start()
        .unwrap();

    let client = Client::connect(sim.socket(), "ov9282-sim").unwrap();
    let mut sensor = client.open::<dyn CameraSensor>("cam0-sensor").unwrap();

    let info = sensor.info().unwrap();
    assert_eq!(info.modes, 6);
    assert_eq!(info.array_width, 1296);
    assert_eq!(info.array_height, 816);

    let mode = sensor.mode(0).unwrap();
    assert_eq!(mode.bayer, BayerOrder::Mono);
    assert_eq!(mode.link.width, 1280);
    assert_eq!(mode.link.height, 800);
    assert_eq!(mode.link.bit_depth, 10);

    let mut consumer = sim.consumer().unwrap();
    consumer.start().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !sim.streaming() {
        assert!(
            std::time::Instant::now() < deadline,
            "ov9282 did not enter streaming state"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    // Advance one frame and verify delivery.
    sim.grant().unwrap();
    let Event::Frame(f0) = consumer.next(Duration::from_secs(2)).unwrap() else {
        panic!("expected first ov9282 frame");
    };
    assert_eq!(f0.id, 0);
    consumer.release(f0).unwrap();

    // Post exposure + gain via group hold and confirm landing on F + 2.
    let landing = sensor.post_values_at(FrameValues {
        identity: 7,
        controls: Controls {
            exposure: Some(200 << 4),
            analogue_gain: Some(0x20),
            frame_length: None,
            digital_gain: None,
        },
    })?;
    assert_eq!(landing.exposure, Some(2));
    assert_eq!(landing.analogue_gain, Some(2));
    assert_eq!(landing.latest, 2);

    let flips_bayer = sensor.set_flips(true, true)?;
    assert_eq!(flips_bayer, BayerOrder::Mono);

    for expected in 1..=2u64 {
        sim.grant().unwrap();
        let Event::Frame(f) = consumer.next(Duration::from_secs(2)).unwrap() else {
            panic!("expected ov9282 frame {expected}");
        };
        assert_eq!(f.id, expected);
        consumer.release(f).unwrap();
    }

    sensor.stop().unwrap();
    Ok(())
}
