//! Steady-state value forwarding allocates nothing once its buffers have grown.

use lemnos_client::{DeviceHealth, DeviceState};
use lemnos_measure::test_alloc::{Counting, allocations};
use lemnos_orion::Shared;
use lemnos_orion::mirror::{Changes, DeviceSpec, ItemSpec, Mirror, Status};
use lemnos_orion::values::{Plain, Reading};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn imu_spec() -> DeviceSpec {
    DeviceSpec {
        index: 0,
        name: "imu".to_owned(),
        driver: "fake-sampled-accelerometer".to_owned(),
        tags: vec!["accelerometer".to_owned()],
        status: Status {
            state: DeviceState::Running,
            health: DeviceHealth::Ok,
            reason: String::new(),
            refusal: 0,
            pushes: String::new(),
        },
        items: ["x", "y", "z"]
            .into_iter()
            .map(|name| ItemSpec {
                name: name.to_owned(),
                unit: "m/s^2".to_owned(),
                plain: Plain::Number { float: true },
            })
            .collect(),
        unpublished: Vec::new(),
        controls: Vec::new(),
    }
}

/// Updating watched devices to the same set and taking numeric readings in steady state must not
/// allocate on the heap.
/// Fails before the change: `Shared::set_watched` allocated a new `HashSet` on every publisher
/// turn.
#[test]
fn steady_state_watched_and_readings_allocate_nothing() {
    let shared = Shared::new().expect("shared");
    shared.set_watched([0u32, 1u32, 2u32]);
    let mut mirror = Mirror::new();
    mirror.set_devices(vec![imu_spec()], None);
    let mut changes = Changes::default();
    mirror.take(&mut changes);
    // Warm up the readings buffer so its capacity is settled.
    for axis in 0..3 {
        mirror.set_reading(0, axis, Reading::Number(axis as f64), 1);
    }
    mirror.take(&mut changes);
    assert_eq!(changes.readings.len(), 3);

    let ((), allocs) = allocations(|| {
        for tick in 2u64..102 {
            shared.set_watched([0u32, 1u32, 2u32]);
            for axis in 0..3 {
                mirror.set_reading(0, axis, Reading::Number((tick + axis as u64) as f64), tick);
            }
            mirror.take(&mut changes);
            assert_eq!(changes.readings.len(), 3);
        }
    });
    assert_eq!(
        allocs, 0,
        "steady-state watched check and numeric readings allocated {allocs} times"
    );
}

#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_mirror_high_rate_forwarding() {
    // Realistic 24-device board where device 20 (IMU) and device 21 (gyro) push bursts of
    // 3-axis readings while 22 other devices sit idle.
    let mut specs = Vec::with_capacity(24);
    for idx in 0u32..24 {
        let mut spec = imu_spec();
        spec.index = idx;
        spec.name = format!("dev{idx}");
        specs.push(spec);
    }
    let mut mirror = Mirror::new();
    mirror.set_devices(specs, None);
    let mut changes = Changes::default();
    mirror.take(&mut changes);
    // Warm up
    for tick in 1u64..1000 {
        for dev in [20u32, 21u32] {
            let _ = mirror.set_readings(
                dev,
                tick,
                [
                    (0, Reading::Number(tick as f64)),
                    (1, Reading::Number((tick + 1) as f64)),
                    (2, Reading::Number((tick + 2) as f64)),
                ],
            );
        }
        mirror.take(&mut changes);
    }
    const ROUNDS: u64 = 500_000;
    let started = std::time::Instant::now();
    for tick in 1000u64..(1000 + ROUNDS) {
        for dev in [20u32, 21u32] {
            let _ = std::hint::black_box(mirror.set_readings(
                dev,
                tick,
                [
                    (0, Reading::Number(tick as f64)),
                    (1, Reading::Number((tick + 1) as f64)),
                    (2, Reading::Number((tick + 2) as f64)),
                ],
            ));
        }
        mirror.take(&mut changes);
        std::hint::black_box(changes.readings.len());
    }
    let ns = started.elapsed().as_nanos() as f64 / ROUNDS as f64;
    println!(
        "lemnos-orion mirror (24 devices, 2 active IMUs, set_readings+take): {ns:.1} ns/batch"
    );
}
