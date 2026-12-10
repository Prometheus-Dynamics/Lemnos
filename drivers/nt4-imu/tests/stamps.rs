//! Batches: every sample, stamped with its own NT4 time once the clocks are synced.

mod support;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::{Gyroscope, STAMPED_RECORD_LEN, Stamp, Stamped};
use lemnos_core::{Decode, Reader};
use support::{Fake, config, ms, start, tick, tick_until};

/// The fake server's clock runs this far ahead of the host's, in µs.
const OFFSET_US: u64 = 7_000_000_000;

/// The NT4 time of a sample taken at the host's `host_ms`.
const fn nt4_time(host_ms: u64) -> u64 {
    host_ms * 1_000 + OFFSET_US
}

fn synced_fake() -> Fake {
    let fake = Fake::start();
    fake.set(|s| s.sync_offset_us = Some(OFFSET_US));
    fake
}

/// A driver bound to a synced fake, with one sample served and batched, so the schema and the
/// clock offset are in place. Returns the time it was served at.
fn ready(fake: &Fake) -> (lemnos_driver_nt4_imu::Nt4Imu, u64) {
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.wait_for("a time sync", |s| s.syncs > 0);
    fake.sample_at(nt4_time(900), [0.0, 0.0, 1.0], [-1.0, 0.0, 0.0]);
    let now = until_gyro_x(&mut imu, 905, -1.0);
    assert_eq!(gyro_batch(&mut imu, 16).len(), 1);
    let mut into = vec![0u8; 16 * STAMPED_RECORD_LEN];
    Accelerometer::read_batch_stamped(&mut imu, &mut into).unwrap();
    (imu, now)
}

fn records(bytes: &[u8]) -> Vec<Stamped> {
    assert_eq!(bytes.len() % STAMPED_RECORD_LEN, 0, "whole records");
    bytes
        .chunks(STAMPED_RECORD_LEN)
        .map(|r| Stamped::decode(&mut Reader::new(r)).unwrap())
        .collect()
}

fn gyro_batch(imu: &mut lemnos_driver_nt4_imu::Nt4Imu, room: usize) -> Vec<Stamped> {
    let mut into = vec![0u8; room * STAMPED_RECORD_LEN];
    let n = Gyroscope::read_batch_stamped(imu, &mut into).unwrap();
    records(&into[..n])
}

/// Ticks until the gyroscope serves `x` on its X axis (in deg/s, as the fake sends it).
fn until_gyro_x(imu: &mut lemnos_driver_nt4_imu::Nt4Imu, from_ms: u64, x: f64) -> u64 {
    let want = x.to_radians() as f32;
    tick_until(imu, from_ms, |imu| {
        Gyroscope::read(imu).is_ok_and(|g| (g.x - want).abs() < 1e-5)
    })
}

/// Each sample keeps its own time: three samples 2 ms apart that come in one tick are stamped
/// 2 ms apart, at the host times they were taken, from the sample clock (mode `Model`).
#[test]
fn batches_carry_each_samples_own_time() {
    let fake = synced_fake();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.wait_for("a time sync", |s| s.syncs > 0);
    fake.sample_at(nt4_time(1_000), [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    let now = until_gyro_x(&mut imu, 1_005, 1.0);
    let first = gyro_batch(&mut imu, 16);
    assert_eq!(first.len(), 1);
    assert_eq!(
        (first[0].stamp, first[0].sample.at_ns),
        (Stamp::Model, ms(1_000))
    );

    for (i, at) in [1_100u64, 1_102, 1_104].into_iter().enumerate() {
        fake.sample_at(nt4_time(at), [0.0, 0.0, 1.0], [10.0 + i as f64, 0.0, 0.0]);
    }
    until_gyro_x(&mut imu, now.max(1_110), 12.0);
    let batch = gyro_batch(&mut imu, 16);
    let stamps: Vec<_> = batch.iter().map(|r| (r.stamp, r.sample.at_ns)).collect();
    assert_eq!(
        stamps,
        [
            (Stamp::Model, ms(1_100)),
            (Stamp::Model, ms(1_102)),
            (Stamp::Model, ms(1_104))
        ]
    );
    assert!((batch[2].sample.value.x - 12f32.to_radians()).abs() < 1e-5);
    assert!(
        gyro_batch(&mut imu, 16).is_empty(),
        "a batch takes its samples"
    );

    // The accelerometer's batch is its own: it still has all four, with the same stamps.
    let mut into = vec![0u8; 16 * STAMPED_RECORD_LEN];
    let n = Accelerometer::read_batch_stamped(&mut imu, &mut into).unwrap();
    let accel = records(&into[..n]);
    assert_eq!(accel.len(), 4);
    assert_eq!(accel[3].sample.at_ns, ms(1_104));
    assert!((accel[3].sample.value.z - 9.806_65).abs() < 1e-4);
}

/// Until the server answers a time sync, a sample is stamped when it came (mode `TickTime`).
#[test]
fn without_a_time_sync_answer_a_sample_is_stamped_when_it_came() {
    let fake = Fake::start();
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.sample_at(nt4_time(1_000), [0.0, 0.0, 1.0], [3.0, 0.0, 0.0]);
    let came = until_gyro_x(&mut imu, 1_200, 3.0);
    let batch = gyro_batch(&mut imu, 16);
    assert_eq!(batch.len(), 1);
    assert_eq!(
        (batch[0].stamp, batch[0].sample.at_ns),
        (Stamp::TickTime, ms(came))
    );
    assert!(fake.set(|s| s.syncs) > 0, "the driver asked");
}

/// A stamp never goes back, and is never later than the sample came.
#[test]
fn stamps_never_go_back_or_ahead_of_when_the_sample_came() {
    let fake = synced_fake();
    let (mut imu, _) = ready(&fake);
    fake.sample_at(nt4_time(1_100), [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]);
    fake.sample_at(nt4_time(1_050), [0.0, 0.0, 1.0], [2.0, 0.0, 0.0]);
    fake.sample_at(nt4_time(9_000), [0.0, 0.0, 1.0], [3.0, 0.0, 0.0]);
    let came = until_gyro_x(&mut imu, 1_200, 3.0);
    let stamps: Vec<_> = gyro_batch(&mut imu, 16)
        .iter()
        .map(|r| r.sample.at_ns)
        .collect();
    assert_eq!(stamps, [ms(1_100), ms(1_100), ms(came)]);
}

/// A batch holds as many whole records as fit, and the rest wait. Samples overwritten before a
/// batch took them are not in it: the batch starts at the oldest still kept.
#[test]
fn a_batch_takes_what_fits_and_skips_what_was_overwritten() {
    let fake = synced_fake();
    let (mut imu, now) = ready(&fake);
    for i in 0..3u64 {
        fake.sample_at(nt4_time(1_000 + i), [0.0; 3], [i as f64, 0.0, 0.0]);
    }
    let now = until_gyro_x(&mut imu, now.max(1_010), 2.0);
    assert_eq!(gyro_batch(&mut imu, 2).len(), 2);
    let rest = gyro_batch(&mut imu, 2);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].sample.at_ns, ms(1_002));

    // 1030 more: the driver keeps the newest 1024.
    for i in 0..1_030u64 {
        fake.sample_at(nt4_time(2_000 + i), [0.0; 3], [100.0 + i as f64, 0.0, 0.0]);
    }
    until_gyro_x(&mut imu, now.max(3_100), 1_129.0);
    let batch = gyro_batch(&mut imu, 2_000);
    assert_eq!(batch.len(), 1_024);
    assert_eq!(batch[0].sample.at_ns, ms(2_006));
    assert!((batch[0].sample.value.x - 106f32.to_radians()).abs() < 1e-4);
}

/// Each time sync answer is the clock difference plus the message's trip to the server, so the
/// driver uses the smallest of them: answers 5 ms and 3 ms slow and one at once give stamps at
/// the sample's own time.
#[test]
fn the_quickest_time_sync_answer_sets_the_offset() {
    let fake = synced_fake();
    fake.set(|s| s.sync_trips_us = [5_000, 0, 3_000].into());
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    // A sync goes out at the bind and then once a second.
    fake.wait_for("the first time sync", |s| s.syncs == 1);
    tick(&mut imu, 1_500);
    fake.wait_for("the second time sync", |s| s.syncs == 2);
    tick(&mut imu, 3_000);
    fake.wait_for("the third time sync", |s| s.syncs == 3);
    fake.sample_at(nt4_time(3_500), [0.0, 0.0, 1.0], [4.0, 0.0, 0.0]);
    until_gyro_x(&mut imu, 3_600, 4.0);
    let batch = gyro_batch(&mut imu, 16);
    assert_eq!(batch.last().map(|r| r.sample.at_ns), Some(ms(3_500)));
}

/// A server that comes back may count its time from elsewhere: after a reconnect the old offset
/// is forgotten, and stamps follow the new server's clock.
#[test]
fn a_reconnect_forgets_the_old_offset() {
    let fake = synced_fake();
    let (mut imu, now) = ready(&fake);
    // The server restarts with its clock 2 s further ahead.
    let (syncs, texts) = fake.set(|s| {
        s.sync_offset_us = Some(OFFSET_US + 2_000_000);
        s.close = true;
        (s.syncs, s.texts.len())
    });
    // The reconnect sends its time sync as it subscribes. The sample below is sent only once the
    // server has both, so its answer and the announce go out first, as a real server's would; the
    // upgrade alone comes before either, and a sample sent then could beat them on a loaded machine.
    let mut at = now;
    while fake.set(|s| s.upgraded < 2 || s.syncs == syncs || s.texts.len() == texts) {
        at += 50;
        tick(&mut imu, at);
        assert!(at < now + 20_000, "the driver never reconnected");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let taken = at + 100;
    fake.sample_at(
        nt4_time(taken) + 2_000_000,
        [0.0, 0.0, 1.0],
        [5.0, 0.0, 0.0],
    );
    until_gyro_x(&mut imu, taken + 1_000, 5.0);
    let batch = gyro_batch(&mut imu, 16);
    let last = batch.last().unwrap();
    assert_eq!((last.stamp, last.sample.at_ns), (Stamp::Model, ms(taken)));
}

/// A sample that came before the schema keeps its own time when the schema comes.
#[test]
fn a_sample_held_for_the_schema_keeps_its_own_time() {
    let fake = synced_fake();
    fake.set(|s| s.hold_schema = true);
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.wait_for("the schema asked for", |s| {
        s.texts.iter().any(|t| t.contains("/.schema/"))
    });
    fake.sample_at(nt4_time(1_000), [0.0, 0.0, 1.0], [6.0, 0.0, 0.0]);
    fake.flushed();
    tick(&mut imu, 1_100);
    fake.send_schema();
    until_gyro_x(&mut imu, 1_110, 6.0);
    let batch = gyro_batch(&mut imu, 16);
    assert_eq!(batch.len(), 1);
    assert_eq!(
        (batch[0].stamp, batch[0].sample.at_ns),
        (Stamp::Model, ms(1_000))
    );
}
