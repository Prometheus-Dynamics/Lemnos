//! Ticks, reads and batches allocate nothing while samples stream in, pings and time syncs
//! included.

mod support;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::{Gyroscope, STAMPED_RECORD_LEN};
use lemnos_measure::test_alloc::{Counting, allocations};
use support::{
    Fake, TOPIC_ID, binary, config, frame, imu_value, start, tick, tick_until, value_message,
};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn streaming_samples_allocate_nothing() {
    let fake = Fake::start();
    fake.set(|s| s.sync_offset_us = Some(1_000_000));
    let addr = fake.addr.to_string();
    let mut imu = start(&config(&addr, &[])).unwrap();
    fake.sample([0.0, 0.0, 1.0], [0.0, 0.0, 0.0]);
    let mut now = tick_until(&mut imu, 0, |imu| Accelerometer::read(imu).is_ok());
    for round in 1..=50u64 {
        // The server's thread allocates its frames; the count is this thread's.
        let message = value_message(
            TOPIC_ID,
            &imu_value([0.0, 0.0, 1.0], [round as f64, 0.0, 0.0]),
        );
        let (a, b) = message.split_at(40);
        fake.set(|s| {
            s.out.push_back(frame(0x9, true, b"p"));
            s.out.push_back(binary(&value_message(
                TOPIC_ID,
                &imu_value([0.0; 3], [0.5; 3]),
            )));
            s.out.push_back(frame(0x2, false, a));
            s.out.push_back(frame(0x0, true, b));
        });
        let want = (round as f64).to_radians() as f32;
        // A quarter second passes on the driver's clock each round, so it pings while counted.
        now += 250;
        let mut seen = false;
        let mut batch = [0u8; 8 * STAMPED_RECORD_LEN];
        let mut batched = 0;
        let ((), count) = allocations(|| {
            for _ in 0..500 {
                now += 10;
                tick(&mut imu, now);
                let accel = Accelerometer::read(&mut imu);
                batched += Gyroscope::read_batch_stamped(&mut imu, &mut batch).unwrap();
                batched += Accelerometer::read_batch(&mut imu, &mut batch).unwrap();
                if Gyroscope::read(&mut imu).is_ok_and(|g| (g.x - want).abs() < 1e-5)
                    && accel.is_ok()
                {
                    seen = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        });
        assert!(seen, "round {round}: its sample was never served");
        assert_eq!(count, 0, "round {round}");
        assert!(batched > 0, "round {round}: its samples were batched");
    }
    assert!(fake.set(|s| s.pings) > 5, "the driver pinged while counted");
    assert!(
        fake.set(|s| s.syncs) > 5,
        "the driver synced its clock while counted"
    );
}
