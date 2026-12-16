//! `SIM-IDENTITY`: optional sensor `identity` and receiver `source` on synthetic cameras.

use lemnos_camera_sim::Sim;
use lemnos_camera_sim::synth::SynthSensor;
use lemnos_client::Client;
use lemnos_contract_camera_receiver::CameraReceiver;
use lemnos_contract_camera_sensor::CameraSensor;
use lemnos_core::Status;

fn read_identity(client: &Client, device: &str) -> Result<String, Status> {
    let mut sensor = client.open::<dyn CameraSensor>(device).unwrap();
    let mut buf = [0u8; 64];
    let len = sensor.identity(&mut buf)?;
    Ok(String::from_utf8(buf[..len].to_vec()).unwrap())
}

fn read_source(client: &Client, device: &str) -> Result<String, Status> {
    let mut receiver = client.open::<dyn CameraReceiver>(device).unwrap();
    let mut buf = [0u8; 64];
    let len = receiver.source(&mut buf)?;
    Ok(String::from_utf8(buf[..len].to_vec()).unwrap())
}

#[test]
fn identity_and_source_cover_match_mismatch_empty_and_unset() {
    let sim = Sim::builder()
        // cam0: matching identity and source.
        .synth(
            SynthSensor::default()
                .identity("ov9782 10-0060")
                .receiver_source("ov9782 10-0060"),
        )
        // cam1: mismatched identity and source.
        .synth(
            SynthSensor::default()
                .identity("ov9782 11-0060")
                .receiver_source("ov9782 10-0060"),
        )
        // cam2: empty source (nothing wired to the receiver) with unset sensor identity.
        .synth(SynthSensor::default().receiver_source(""))
        // cam3: both unset -> NOT_SUPPORTED on both sides.
        .synth(SynthSensor::default())
        .start()
        .unwrap();

    let client = Client::connect(sim.socket(), "identity-test").unwrap();

    assert_eq!(
        read_identity(&client, "cam0-sensor"),
        Ok("ov9782 10-0060".to_string())
    );
    assert_eq!(
        read_source(&client, "cam0-receiver"),
        Ok("ov9782 10-0060".to_string())
    );

    assert_eq!(
        read_identity(&client, "cam1-sensor"),
        Ok("ov9782 11-0060".to_string())
    );
    assert_eq!(
        read_source(&client, "cam1-receiver"),
        Ok("ov9782 10-0060".to_string())
    );

    assert_eq!(
        read_identity(&client, "cam2-sensor"),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(read_source(&client, "cam2-receiver"), Ok(String::new()));

    assert_eq!(
        read_identity(&client, "cam3-sensor"),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        read_source(&client, "cam3-receiver"),
        Err(Status::NOT_SUPPORTED)
    );

    // Undersized out buffers are refused with BUFFER_TOO_SMALL on both methods.
    let mut sensor = client.open::<dyn CameraSensor>("cam0-sensor").unwrap();
    let mut tiny = [0u8; 4];
    assert_eq!(sensor.identity(&mut tiny), Err(Status::BUFFER_TOO_SMALL));
    let mut receiver = client.open::<dyn CameraReceiver>("cam0-receiver").unwrap();
    assert_eq!(receiver.source(&mut tiny), Err(Status::BUFFER_TOO_SMALL));
}
