//! Steady-state reads of `linux-usb` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_system_usb::{SystemUsb, UsbSummary};
use lemnos_driver_linux_usb::LinuxUsb;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

struct TempUsb(PathBuf);

impl TempUsb {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-linux-usb-alloc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("usb1")).unwrap();
        std::fs::write(dir.join("usb1/idVendor"), "1d6b\n").unwrap();
        std::fs::create_dir_all(dir.join("1-1")).unwrap();
        std::fs::write(dir.join("1-1/idVendor"), "046d\n").unwrap();
        std::fs::write(dir.join("1-1/speed"), "480\n").unwrap();
        std::fs::write(dir.join("1-1/bConfigurationValue"), "1\n").unwrap();
        std::fs::write(dir.join("1-1/bMaxPower"), "250mA\n").unwrap();
        Self(dir)
    }
}

impl Drop for TempUsb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn steady_state_read_allocates_nothing() {
    let dir = TempUsb::new();
    let mut drv = LinuxUsb::open(&dir.0).unwrap();
    let _ = drv.read().unwrap();

    let (last, allocs) = allocations(|| {
        let mut last = UsbSummary::default();
        for _ in 0..16 {
            last = drv.read().unwrap();
        }
        last
    });
    assert_eq!(allocs, 0, "linux-usb read allocated in steady state");
    assert_eq!(last.root_hub_count, 1);
    assert_eq!(last.device_count, 1);
    assert_eq!(last.high_speed_count, 1);
    assert_eq!(last.max_power_ma, 250);
}
