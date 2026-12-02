//! `SIM-UNLINKED`: unlinked sensors (no chain) and leading unlinked receivers listed before the
//! linked camera so discovery that takes the first receiver is caught.

use std::time::Duration;

use lemnos_camera_sim::synth::SynthSensor;
use lemnos_camera_sim::{Event, Pace, Sim};
use lemnos_client::{Client, follow};
use lemnos_contract_camera_receiver::CameraReceiver;
use lemnos_core::Status;

#[test]
fn an_unlinked_sensor_gives_no_chain_while_a_linked_sensor_streams() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .synth(SynthSensor::default().unlinked())
        .synth(SynthSensor::default())
        .start()
        .unwrap();

    let client = Client::connect(sim.socket(), "unlinked-sensor").unwrap();
    let devices = client.list().unwrap();

    let cam0 = devices.iter().find(|d| d.name == "cam0-sensor").unwrap();
    assert_eq!(cam0.link, None, "cam0-sensor must have no receiver link");
    let cam0_chain: Vec<&str> = follow(&devices, "cam0-sensor")
        .into_iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(cam0_chain, ["cam0-sensor"]);

    let cam1 = devices.iter().find(|d| d.name == "cam1-sensor").unwrap();
    assert_eq!(cam1.link.as_deref(), Some("cam1-receiver"));
    let cam1_chain: Vec<&str> = follow(&devices, "cam1-sensor")
        .into_iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(cam1_chain, ["cam1-sensor", "cam1-receiver"]);

    // The linked camera still delivers frames.
    let mut consumer = sim.consumer_of("cam1", 0).unwrap();
    consumer.start().unwrap();
    let Event::Frame(frame) = consumer.next(Duration::from_secs(2)).unwrap() else {
        panic!("expected a frame from the linked camera");
    };
    consumer.release(frame).unwrap();
}

#[test]
fn a_leading_unlinked_receiver_lists_before_the_linked_one_and_breaks_nothing() {
    let sim = Sim::builder()
        .pace(Pace::Lockstep)
        .unlinked_receiver()
        .unlinked_receiver_with_source("")
        .synth(
            SynthSensor::default()
                .identity("ov9782 10-0060")
                .receiver_source("ov9782 10-0060"),
        )
        .start()
        .unwrap();

    let client = Client::connect(sim.socket(), "leading-receiver").unwrap();
    let devices = client.list().unwrap();
    let receivers: Vec<&str> = devices
        .iter()
        .filter(|d| d.tags.iter().any(|t| t == "camera.receiver/1"))
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(
        receivers,
        ["unlinked0-receiver", "unlinked1-receiver", "cam0-receiver"]
    );

    for name in ["unlinked0-receiver", "unlinked1-receiver"] {
        let entry = devices.iter().find(|d| d.name == name).unwrap();
        assert_eq!(entry.link, None);
    }

    // unlinked0 has unset source -> NOT_SUPPORTED; unlinked1 has empty source -> "".
    let mut r0 = client
        .open::<dyn CameraReceiver>("unlinked0-receiver")
        .unwrap();
    let mut buf = [0u8; 32];
    assert_eq!(r0.source(&mut buf), Err(Status::NOT_SUPPORTED));

    let mut r1 = client
        .open::<dyn CameraReceiver>("unlinked1-receiver")
        .unwrap();
    assert_eq!(r1.source(&mut buf), Ok(0));

    // cam0-sensor still links to cam0-receiver and delivers frames.
    let chain: Vec<&str> = follow(&devices, "cam0-sensor")
        .into_iter()
        .map(|d| d.name.as_str())
        .collect();
    assert_eq!(chain, ["cam0-sensor", "cam0-receiver"]);

    let mut consumer = sim.consumer_of("cam0", 0).unwrap();
    consumer.start().unwrap();
    let Event::Frame(frame) = consumer.next(Duration::from_secs(2)).unwrap() else {
        panic!("expected a frame from cam0");
    };
    consumer.release(frame).unwrap();
}
