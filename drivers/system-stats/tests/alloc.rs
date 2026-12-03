//! Steady-state reads of `system-stats` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_system_stats::{Stats, SystemStats as SystemStatsContract};
use lemnos_driver_system_stats::SystemStats;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempProc(PathBuf);

impl TempProc {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-system-stats-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp proc dir");
        std::fs::write(dir.join("stat"), "cpu  100 20 50 800 30 5 5 0 0 0\n").unwrap();
        std::fs::write(
            dir.join("meminfo"),
            "MemTotal:        4096000 kB\nMemFree:         1024000 kB\nMemAvailable:    3072000 kB\n",
        )
        .unwrap();
        std::fs::write(dir.join("loadavg"), "0.42 1.25 0.99 2/314 1923\n").unwrap();
        std::fs::write(dir.join("uptime"), "1234.56 4800.12\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempProc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_read_allocates_nothing() {
    let proc = TempProc::new();
    let mut driver = SystemStats::open(&proc.0).expect("open");
    // Warm up the first read.
    let first = driver.read().expect("first read");
    assert_eq!(first.mem_total_kib, 4_096_000);

    let (last, allocs) = allocations(|| {
        let mut last = Stats::default();
        for _ in 0..16 {
            last = driver.read().expect("steady read");
        }
        last
    });
    assert_eq!(allocs, 0, "system-stats read allocated in steady state");
    assert_eq!(last.load_5m_centi, 125);
    assert_eq!(last.uptime_ms, 1_234_560);
}
