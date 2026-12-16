//! The driver against a fake NT4 server on a loopback port.

mod support;

use std::f32::consts::PI;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_core::{Config, ConfigValue, Health, Lifecycle, Status, Vector3};
use lemnos_driver_nt4_imu::Nt4Imu;
use support::{
    Fake, TOPIC_ID, binary, config, frame, imu_value, start, tick, tick_until, value_message,
};

fn near(v: Vector3, want: [f32; 3]) -> bool {
    (v.x - want[0]).abs() < 1e-4 && (v.y - want[1]).abs() < 1e-4 && (v.z - want[2]).abs() < 1e-4
}

const G: f32 = 9.806_65;
const DEG: f32 = PI / 180.0;

/// A sample in g and deg/s is served in m/s² and rad/s, from the fields the schema places.
#[test]
fn a_sample_is_served_in_si_units_from_the_fields_the_schema_places() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.wait_for("the schema's subscription", |s| {
        s.texts
            .iter()
            .any(|t| t.contains("/.schema/struct:IMUData"))
    });
    let first = &fake.set(|s| s.texts[0].clone());
    assert!(first.contains(r#""topics":["/imu/data"]"#), "{first}");
    assert!(first.contains(r#""periodic":0.01"#), "{first}");
    assert!(
        first.contains(r#""all":true"#),
        "every sample, for batches: {first}"
    );

    assert_eq!(
        Accelerometer::read(&mut imu),
        Err(Status::TIMED_OUT),
        "no sample yet"
    );
    fake.sample([0.0, 0.5, 1.0], [-0.42, 0.28, 90.0]);
    tick_until(&mut imu, 1_000, |imu| Accelerometer::read(imu).is_ok());
    assert!(near(
        Accelerometer::read(&mut imu).unwrap(),
        [0.0, 0.5 * G, G]
    ));
    assert!(near(
        Gyroscope::read(&mut imu).unwrap(),
        [-0.42 * DEG, 0.28 * DEG, 90.0 * DEG]
    ));
    assert_eq!(imu.health(), Health::Ok);
    assert!(!fake.set(|s| s.unmasked), "every client frame is masked");
}

/// The schema decides where each field is. Units in m/s² and rad/s pass through.
#[test]
fn another_layout_and_si_units_are_read_as_the_schema_and_config_say() {
    let fake = Fake::with(|s| {
        s.announce = true;
        s.topic_type = "struct:Motion".into();
        s.schema = "float rate[3];int16 n;double accel[3];double gyro_unused[3]".into();
    });
    let addr = fake.addr.to_string();
    let entries = [
        ("server", ConfigValue::Str(&addr)),
        ("topic", ConfigValue::Str("/imu/data")),
        ("accel_unit", ConfigValue::Str("m/s2")),
        ("gyro_unit", ConfigValue::Str("rad/s")),
        ("gyro_field", ConfigValue::Str("rate")),
    ];
    let mut imu = start(&entries).unwrap();
    let mut value = Vec::new();
    for v in [0.1f32, 0.2, 0.3] {
        value.extend(v.to_le_bytes());
    }
    value.extend(7i16.to_le_bytes());
    for v in [1.0f64, 2.0, 9.5, 0.0, 0.0, 0.0] {
        value.extend(v.to_le_bytes());
    }
    fake.set(|s| s.out.push_back(binary(&value_message(TOPIC_ID, &value))));
    tick_until(&mut imu, 0, |imu| Gyroscope::read(imu).is_ok());
    assert!(near(Gyroscope::read(&mut imu).unwrap(), [0.1, 0.2, 0.3]));
    assert!(near(
        Accelerometer::read(&mut imu).unwrap(),
        [1.0, 2.0, 9.5]
    ));
}

/// A sample that comes after the topic's announce and before its schema is kept and read once the
/// schema comes.
#[test]
fn a_sample_before_the_schema_is_read_when_the_schema_comes() {
    let fake = Fake::start();
    fake.set(|s| s.hold_schema = true);
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.wait_for("the schema asked for", |s| {
        s.texts.iter().any(|t| t.contains("/.schema/"))
    });
    fake.sample([0.0, 0.0, 1.0], [0.0, 0.0, 0.0]);
    fake.flushed();
    tick(&mut imu, 0);
    assert_eq!(
        Accelerometer::read(&mut imu),
        Err(Status::TIMED_OUT),
        "no schema yet"
    );
    fake.send_schema();
    tick_until(&mut imu, 10, |imu| Accelerometer::read(imu).is_ok());
    assert!(near(Accelerometer::read(&mut imu).unwrap(), [0.0, 0.0, G]));
}

/// No sample within stale_ms: the reads answer TIMED_OUT and health says so; the next sample
/// clears it.
#[test]
fn a_stale_sample_is_not_served() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[("stale_ms", ConfigValue::Int(100))])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [1.0, 2.0, 3.0]);
    let at = tick_until(&mut imu, 0, |imu| Gyroscope::read(imu).is_ok());
    tick(&mut imu, at + 100);
    assert!(
        Gyroscope::read(&mut imu).is_ok(),
        "100 ms old is still served"
    );
    tick(&mut imu, at + 101);
    assert_eq!(Gyroscope::read(&mut imu), Err(Status::TIMED_OUT));
    assert_eq!(Accelerometer::read(&mut imu), Err(Status::TIMED_OUT));
    assert!(matches!(imu.health(), Health::Degraded(_)));
    fake.sample([0.0, 0.0, 1.0], [1.0, 2.0, 3.0]);
    tick_until(&mut imu, at + 200, |imu| Gyroscope::read(imu).is_ok());
    assert_eq!(imu.health(), Health::Ok);
}

/// The server closes: health says so, the driver connects again on a backoff that doubles and is
/// capped at 8 s, subscribes again, and reads resume.
#[test]
fn a_lost_server_is_reconnected_on_a_capped_backoff() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [0.0, 0.0, 0.0]);
    tick_until(&mut imu, 0, |imu| Accelerometer::read(imu).is_ok());

    // The next 8 connections are refused, then one is taken.
    fake.set(|s| {
        s.refuse_next = 8;
        s.close = true;
    });
    let lost_at = tick_until(&mut imu, 10_000, |imu| {
        matches!(imu.health(), Health::Failed(_))
    });
    let mut now = lost_at;
    let mut waits = Vec::new();
    for _ in 0..9 {
        let next = tick(&mut imu, now).unwrap();
        waits.push(next - now);
        now = next;
        assert!(matches!(imu.health(), Health::Failed(_)));
    }
    // The wait the loss set, then one doubled wait after each refused connection, capped.
    assert_eq!(waits[0], 100);
    assert_eq!(&waits[1..], &[200, 400, 800, 1600, 3200, 6400, 8000, 8000]);

    tick(&mut imu, now);
    assert_eq!(fake.set(|s| s.upgraded), 2, "connected again");
    fake.wait_for("the subscription again", |s| {
        s.texts
            .iter()
            .filter(|t| t.contains("\"/imu/data\""))
            .count()
            == 2
    });
    fake.sample([0.0, 1.0, 0.0], [0.0, 0.0, 0.0]);
    tick_until(&mut imu, now + 10, |imu| {
        Accelerometer::read(imu).is_ok_and(|v| (v.y - G).abs() < 1e-4)
    });
    assert_eq!(imu.health(), Health::Ok);
}

/// The publisher goes away (its host daemon restarts) and comes back. While it is gone, health says
/// the driver is reconnecting and the reads answer TIMED_OUT once the last sample is older than
/// stale_ms. The same driver connects again on its own and serves the new readings.
#[test]
fn a_publisher_that_goes_away_and_comes_back_is_read_again() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[("stale_ms", ConfigValue::Int(100))])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let at = tick_until(&mut imu, 0, |imu| Gyroscope::read(imu).is_ok());

    // It goes: the connection closes and the next three are turned away.
    fake.set(|s| {
        s.refuse_next = 3;
        s.close = true;
    });
    let lost_at = tick_until(&mut imu, at + 10, |imu| {
        matches!(imu.health(), Health::Failed(_))
    });
    let Health::Failed(why) = imu.health() else {
        unreachable!()
    };
    assert!(why.contains("reconnecting"), "{why}");
    let stale = lost_at.max(at + 101);
    tick(&mut imu, stale);
    assert_eq!(Gyroscope::read(&mut imu), Err(Status::TIMED_OUT));
    assert_eq!(Accelerometer::read(&mut imu), Err(Status::TIMED_OUT));
    assert!(matches!(imu.health(), Health::Failed(_)));

    // It comes back: the driver connects again within the doubled waits, with no restart.
    let mut now = stale;
    while fake.set(|s| s.upgraded) < 2 {
        now += 50;
        tick(&mut imu, now);
        assert!(now < lost_at + 2_000, "not connected again by {now} ms");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    fake.wait_for("the subscription again", |s| {
        s.texts
            .iter()
            .filter(|t| t.contains("\"/imu/data\""))
            .count()
            == 2
    });
    fake.sample([0.0, 1.0, 0.0], [0.0, 2.0, 0.0]);
    tick_until(&mut imu, now + 10, |imu| {
        Gyroscope::read(imu).is_ok_and(|v| (v.y - 2.0 * DEG).abs() < 1e-4)
    });
    assert!(Accelerometer::read(&mut imu).is_ok_and(|v| (v.y - G).abs() < 1e-4));
    assert_eq!(imu.health(), Health::Ok);
}

/// A publisher that never pauses (here every 2 ms, the reference IMU's rate) does not hold the
/// bind: it ends as soon as the topic is announced.
#[test]
fn the_bind_ends_soon_while_samples_stream() {
    let fake = Fake::start();
    fake.set(|s| s.stream_ms = 2);
    let addr = fake.addr.to_string();
    // The bind runs on its own thread, so a bind that never ends fails here instead of hanging.
    let (done, bound) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let began = std::time::Instant::now();
        let imu = start(&config(&addr, &[]));
        let _ = done.send((imu, began.elapsed()));
    });
    let (imu, took) = bound
        .recv_timeout(std::time::Duration::from_secs(2))
        .expect("the bind did not end while samples streamed");
    let mut imu = imu.unwrap();
    assert!(
        took < std::time::Duration::from_millis(400),
        "bound in {took:?}"
    );
    let began = std::time::Instant::now();
    tick_until(&mut imu, 0, |imu| Accelerometer::read(imu).is_ok());
    for t in 0..20 {
        tick(&mut imu, 10_000 + t * 10);
    }
    assert!(
        began.elapsed() < std::time::Duration::from_secs(2),
        "ticks returned in {:?}",
        began.elapsed()
    );
}

#[test]
fn no_server_or_no_topic_refuses_the_bind_as_absent() {
    // A port nothing listens on: bind and drop a listener.
    let free = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    assert_eq!(start(&config(&free, &[])).err(), Some(Status::NO_DEVICE));

    let fake = Fake::with(|s| s.announce = false);
    let addr = fake.addr.to_string();
    assert_eq!(start(&config(&addr, &[])).err(), Some(Status::NO_DEVICE));

    let fake = Fake::with(|s| {
        s.announce = true;
        s.topic_type = "double[]".into();
    });
    let addr = fake.addr.to_string();
    assert_eq!(
        start(&config(&addr, &[])).err(),
        Some(Status::NOT_SUPPORTED),
        "not a struct"
    );

    let fake = Fake::with(|s| s.refuse_next = 1);
    let addr = fake.addr.to_string();
    assert_eq!(
        start(&config(&addr, &[])).err(),
        Some(Status::IO),
        "not an NT4 server"
    );
}

/// A schema without the field: health says why and the reads and batches answer NOT_SUPPORTED.
#[test]
fn a_schema_without_the_field_is_reported() {
    let fake = Fake::with(|s| {
        s.announce = true;
        s.topic_type = "struct:IMUData".into();
        s.schema = "double accel[3];double quat[4]".into();
    });
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [0.0, 0.0, 0.0]);
    tick_until(&mut imu, 0, |imu| {
        Gyroscope::read(imu) == Err(Status::NOT_SUPPORTED)
    });
    assert_eq!(Accelerometer::read(&mut imu), Err(Status::NOT_SUPPORTED));
    let mut into = [0u8; 256];
    assert_eq!(
        Accelerometer::read_batch(&mut imu, &mut into),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(
        Gyroscope::read_batch_stamped(&mut imu, &mut into),
        Err(Status::NOT_SUPPORTED)
    );
    assert!(matches!(imu.health(), Health::Failed(_)));
}

/// A sample that is not finite, or too short, is dropped; the last good one stays.
#[test]
fn a_bad_sample_is_dropped_and_reported() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [0.0, 0.0, 0.0]);
    let at = tick_until(&mut imu, 0, |imu| Accelerometer::read(imu).is_ok());
    fake.sample([f64::NAN, 0.0, 1.0], [0.0, 0.0, 0.0]);
    tick_until(&mut imu, at + 10, |imu| {
        matches!(imu.health(), Health::Degraded(_))
    });
    assert!(near(Accelerometer::read(&mut imu).unwrap(), [0.0, 0.0, G]));
    fake.set(|s| {
        s.out
            .push_back(binary(&value_message(TOPIC_ID, &[0u8; 40])))
    });
    fake.flushed();
    tick(&mut imu, at + 400);
    assert!(matches!(imu.health(), Health::Degraded(_)));
}

/// A message sent in two frames is read whole; a server ping is answered with its payload, and the
/// driver pings once a second.
#[test]
fn pieces_and_pings() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    let message = value_message(TOPIC_ID, &imu_value([0.0, 0.0, 2.0], [0.0, 0.0, 0.0]));
    let (a, b) = message.split_at(50);
    fake.set(|s| {
        s.out.push_back(frame(0x2, false, a));
        s.out.push_back(frame(0x9, true, b"hi"));
        s.out.push_back(frame(0x0, true, b));
    });
    tick_until(&mut imu, 0, |imu| Accelerometer::read(imu).is_ok());
    assert!(near(
        Accelerometer::read(&mut imu).unwrap(),
        [0.0, 0.0, 2.0 * G]
    ));
    fake.wait_for("the pong", |s| s.pongs.iter().any(|p| p == b"hi"));
    let pings = fake.set(|s| s.pings);
    tick(&mut imu, 5_000);
    fake.wait_for("a ping", |s| s.pings > pings);
}

#[test]
fn the_settings_are_checked() {
    let check = |entries: &[(&str, ConfigValue<'_>)]| {
        <Nt4Imu as Lifecycle>::check_config(&Config::new(entries)).map_err(|e| e.key.to_owned())
    };
    let ok = config("127.0.0.1:6810", &[]);
    assert_eq!(check(&ok), Ok(()));
    let without = |key: &str| {
        ok.iter()
            .filter(|(k, _)| *k != key)
            .cloned()
            .collect::<Vec<_>>()
    };
    assert!(
        check(&without("accel_unit")).is_err(),
        "the units are required"
    );
    assert!(check(&without("gyro_unit")).is_err());
    assert!(check(&without("topic")).is_err());
    let with = |key: &'static str, value: ConfigValue<'static>| {
        let mut e = ok.clone();
        e.retain(|(k, _)| *k != key);
        e.push((key, value));
        e
    };
    assert_eq!(
        check(&with("server", ConfigValue::Str("localhost:5810"))),
        Err("server".into())
    );
    assert_eq!(
        check(&with("accel_unit", ConfigValue::Str("mg"))),
        Err("accel_unit".into())
    );
    assert_eq!(
        check(&with("gyro_unit", ConfigValue::Str("dps"))),
        Err("gyro_unit".into())
    );
    assert_eq!(
        check(&with("topic", ConfigValue::Str("/a\"b"))),
        Err("topic".into())
    );
    assert_eq!(
        check(&with("period_ms", ConfigValue::Int(0))),
        Err("period_ms".into())
    );
    assert_eq!(
        check(&with("stale_ms", ConfigValue::Int(5))),
        Err("stale_ms".into())
    );
    assert_eq!(check(&with("period_ms", ConfigValue::Int(1000))), Ok(()));
}

/// Each sensor's calibration is applied as a sample is taken, so a read and a batch record carry
/// the same corrected value, and each sensor names its own calibration.
#[test]
fn reads_and_batches_go_through_each_sensors_own_calibration() {
    use lemnos_axis_cal::{Correction, Sensor};
    use lemnos_contract_gyroscope::{STAMPED_RECORD_LEN, Stamped};
    use lemnos_core::{Decode, Reader};
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let gyro = Correction::new(
        Sensor::Gyro,
        [f64::from(0.5 * DEG), 0.0, 0.0],
        [[1.0, 0.0, 0.0], [0.0, 2.0, 0.0], [0.0, 0.0, 1.0]],
    )
    .unwrap();
    let extra: Vec<(&str, ConfigValue<'_>)> = gyro
        .values()
        .into_iter()
        .map(|(k, v)| (k, ConfigValue::Float(v)))
        .collect();
    let mut imu = start(&config(&addr, &extra)).unwrap();
    fake.sample([0.0, 0.0, 1.0], [1.5, 1.0, 0.0]);
    tick_until(&mut imu, 1_000, |imu| Gyroscope::read(imu).is_ok());
    let read = Gyroscope::read(&mut imu).unwrap();
    assert!(near(read, [1.0 * DEG, 2.0 * DEG, 0.0]), "{read:?}");
    assert!(near(Accelerometer::read(&mut imu).unwrap(), [0.0, 0.0, G]));
    let mut into = vec![0u8; 4 * STAMPED_RECORD_LEN];
    let n = Gyroscope::read_batch_stamped(&mut imu, &mut into).unwrap();
    assert_eq!(n, STAMPED_RECORD_LEN);
    let record = Stamped::decode(&mut Reader::new(&into[..n])).unwrap();
    assert!(
        near(record.sample.value, [1.0 * DEG, 2.0 * DEG, 0.0]),
        "{record:?}"
    );
    assert_eq!(Gyroscope::calibration(&mut imu).unwrap(), gyro.id());
    assert_eq!(Accelerometer::calibration(&mut imu).unwrap(), 0);

    let mut half = extra.clone();
    half.retain(|(k, _)| *k != "gyro_cal_matrix_yy");
    assert_eq!(
        <Nt4Imu as Lifecycle>::check_config(&Config::new(&config(&addr, &half))).map_err(|e| e.key),
        Err("gyro_cal_matrix_yy")
    );
}
