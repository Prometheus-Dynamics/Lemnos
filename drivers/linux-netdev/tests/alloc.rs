//! Steady-state reads of `linux-netdev` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_system_netdev::{NetdevStats, OPERSTATE_UP, SystemNetdev};
use lemnos_driver_linux_netdev::LinuxNetdev;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempNet(PathBuf);

impl TempNet {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-linux-netdev-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let stats = dir.join("can0/statistics");
        std::fs::create_dir_all(&stats).unwrap();
        std::fs::write(dir.join("can0/operstate"), "up\n").unwrap();
        std::fs::write(dir.join("can0/type"), "280\n").unwrap();
        std::fs::write(dir.join("can0/carrier"), "1\n").unwrap();
        std::fs::write(dir.join("can0/mtu"), "72\n").unwrap();
        std::fs::write(dir.join("can0/tx_queue_len"), "64\n").unwrap();
        std::fs::write(stats.join("rx_bytes"), "4096\n").unwrap();
        std::fs::write(stats.join("tx_bytes"), "8192\n").unwrap();
        std::fs::write(stats.join("rx_packets"), "512\n").unwrap();
        std::fs::write(stats.join("tx_packets"), "1024\n").unwrap();
        std::fs::write(dir.join("can0/can_state"), "ERROR-ACTIVE\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempNet {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_read_allocates_nothing() {
    let dir = TempNet::new();
    let mut drv = LinuxNetdev::open(&dir.0, "can0").unwrap();
    let _ = drv.read().unwrap();

    let (last, allocs) = allocations(|| {
        let mut last = NetdevStats::default();
        for _ in 0..16 {
            last = drv.read().unwrap();
        }
        last
    });
    assert_eq!(allocs, 0, "linux-netdev read allocated in steady state");
    assert_eq!(last.operstate, OPERSTATE_UP);
    assert!(last.is_can);
    assert_eq!(last.rx_packets, 512);
}
