//! Steady-state reads of `hwmon-power`, `hwmon-temperature`, and `hwmon-voltage` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_power_monitor::PowerMonitor;
use lemnos_contract_temperature::Temperature;
use lemnos_contract_voltage::Voltage;
use lemnos_driver_hwmon_sensor::{HwmonPower, HwmonTemperature, HwmonVoltage};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempHwmon(PathBuf);

impl TempHwmon {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-hwmon-sensor-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("in0_input"), "3300\n").unwrap();
        std::fs::write(dir.join("in1_input"), "12000\n").unwrap();
        std::fs::write(dir.join("curr1_input"), "1250\n").unwrap();
        std::fs::write(dir.join("power1_input"), "15000000\n").unwrap();
        std::fs::write(dir.join("temp1_input"), "42500\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempHwmon {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_reads_allocate_nothing() {
    let dir = TempHwmon::new();
    let mut power = HwmonPower::open(&dir.0, 1, Some(1), Some(1)).unwrap();
    let mut temp = HwmonTemperature::open(&dir.0, 1).unwrap();
    let mut volt = HwmonVoltage::open(&dir.0, 0).unwrap();

    // Warm up first read.
    let _ = power.read().unwrap();
    let _ = temp.read().unwrap();
    let _ = volt.read().unwrap();

    let ((p, t, v), allocs) = allocations(|| {
        let mut p = Default::default();
        let mut t = 0.0;
        let mut v = 0.0;
        for _ in 0..16 {
            p = power.read().unwrap();
            t = temp.read().unwrap();
            v = volt.read().unwrap();
        }
        (p, t, v)
    });
    assert_eq!(allocs, 0, "hwmon-sensor reads allocated in steady state");
    assert!((p.bus_v - 12.0).abs() < 1e-3);
    assert!((t - 42.5).abs() < 1e-3);
    assert!((v - 3.3).abs() < 1e-3);
}

#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_steady_state_reads() {
    let dir = TempHwmon::new();
    let mut power = HwmonPower::open(&dir.0, 1, Some(1), Some(1)).unwrap();
    let mut temp = HwmonTemperature::open(&dir.0, 1).unwrap();
    let mut volt = HwmonVoltage::open(&dir.0, 0).unwrap();
    for _ in 0..500 {
        let _ = std::hint::black_box(power.read().unwrap());
        let _ = std::hint::black_box(temp.read().unwrap());
        let _ = std::hint::black_box(volt.read().unwrap());
    }
    const ROUNDS: u64 = 20_000;
    let started = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let _ = std::hint::black_box(power.read().unwrap());
        let _ = std::hint::black_box(temp.read().unwrap());
        let _ = std::hint::black_box(volt.read().unwrap());
    }
    let ns = started.elapsed().as_nanos() as f64 / ROUNDS as f64;
    println!("hwmon-sensor (power+temp+volt, 5 attrs): {ns:.1} ns/poll");
}
