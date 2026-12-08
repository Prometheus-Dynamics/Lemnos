//! Steady-state reads of `linux-storage` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_system_storage::{StorageStats, SystemStorage};
use lemnos_driver_linux_storage::LinuxStorage;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempStorage(PathBuf);

impl TempStorage {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-linux-storage-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dev = dir.join("sys_block/mmcblk0/device");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(
            dir.join("sys_block/mmcblk0/stat"),
            "10 0 1024 5 20 0 2048 10 0 12 15\n",
        )
        .unwrap();
        std::fs::write(dev.join("life_time"), "0x01 0x01\n").unwrap();
        std::fs::write(dev.join("pre_eol_info"), "0x01\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempStorage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_read_allocates_nothing() {
    let dir = TempStorage::new();
    let sys_block = dir.0.join("sys_block");
    let mut drv = LinuxStorage::open(&dir.0, Some("mmcblk0"), &sys_block).unwrap();
    let _ = drv.read().unwrap();

    let (last, allocs) = allocations(|| {
        let mut last = StorageStats::default();
        for _ in 0..16 {
            last = drv.read().unwrap();
        }
        last
    });
    assert_eq!(allocs, 0, "linux-storage read allocated in steady state");
    assert_eq!(last.read_sectors, 1024);
    assert_eq!(last.write_sectors, 2048);
    assert_eq!(last.life_time_a, 1);
}

#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_steady_state_reads() {
    let dir = TempStorage::new();
    let sys_block = dir.0.join("sys_block");
    let mut drv = LinuxStorage::open(&dir.0, Some("mmcblk0"), &sys_block).unwrap();
    for _ in 0..500 {
        let _ = std::hint::black_box(drv.read().unwrap());
    }
    const ROUNDS: u64 = 20_000;
    let started = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let _ = std::hint::black_box(drv.read().unwrap());
    }
    let ns = started.elapsed().as_nanos() as f64 / ROUNDS as f64;
    println!("linux-storage (statvfs + 3 sysfs attrs): {ns:.1} ns/poll");
}
