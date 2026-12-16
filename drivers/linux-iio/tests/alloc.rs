//! Steady-state reads of `linux-iio-imu` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_core::Vector3;
use lemnos_driver_linux_iio::LinuxIioImu;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempIio(PathBuf);

impl TempIio {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-linux-iio-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("in_accel_x_raw"), "0\n").unwrap();
        std::fs::write(dir.join("in_accel_y_raw"), "0\n").unwrap();
        std::fs::write(dir.join("in_accel_z_raw"), "16384\n").unwrap();
        std::fs::write(dir.join("in_accel_scale"), "0.00059855\n").unwrap();
        std::fs::write(dir.join("in_anglvel_x_raw"), "0\n").unwrap();
        std::fs::write(dir.join("in_anglvel_y_raw"), "0\n").unwrap();
        std::fs::write(dir.join("in_anglvel_z_raw"), "100\n").unwrap();
        std::fs::write(dir.join("in_anglvel_scale"), "0.001\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempIio {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_read_allocates_nothing() {
    let dir = TempIio::new();
    let mut imu = LinuxIioImu::open_dir(&dir.0).unwrap();
    let _ = Accelerometer::read(&mut imu).unwrap();
    let _ = Gyroscope::read(&mut imu).unwrap();

    let ((a, g), allocs) = allocations(|| {
        let mut a = Vector3::default();
        let mut g = Vector3::default();
        for _ in 0..32 {
            a = Accelerometer::read(&mut imu).unwrap();
            g = Gyroscope::read(&mut imu).unwrap();
        }
        (a, g)
    });
    assert_eq!(allocs, 0, "linux-iio-imu read allocated in steady state");
    assert!((a.z - 9.806643).abs() < 1e-3);
    assert!((g.z - 0.1).abs() < 1e-5);
}

#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_steady_state_reads() {
    let dir = TempIio::new();
    let mut imu = LinuxIioImu::open_dir(&dir.0).unwrap();
    for _ in 0..500 {
        let _ = std::hint::black_box(Accelerometer::read(&mut imu).unwrap());
        let _ = std::hint::black_box(Gyroscope::read(&mut imu).unwrap());
    }
    const ROUNDS: u64 = 20_000;
    let started = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let _ = std::hint::black_box(Accelerometer::read(&mut imu).unwrap());
        let _ = std::hint::black_box(Gyroscope::read(&mut imu).unwrap());
    }
    let ns = started.elapsed().as_nanos() as f64 / ROUNDS as f64;
    println!("linux-iio-imu (accel+gyro, 6 attrs): {ns:.1} ns/poll");
}
