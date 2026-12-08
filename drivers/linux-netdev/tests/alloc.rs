//! Steady-state reads of `linux-netdev` allocate nothing.

use std::path::PathBuf;

use lemnos_contract_system_netdev::{
    CAN_STATE_ERROR_WARNING, NetdevStats, OPERSTATE_UP, SystemNetdev,
};
use lemnos_driver_linux_netdev::{LinkSource, LinuxNetdev};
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
        Self(dir)
    }
}

impl Drop for TempNet {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One netlink attribute, padded to four bytes.
fn attr(kind: u16, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&((4 + payload.len()) as u16).to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(payload);
    while out.len() % 4 != 0 {
        out.push(0);
    }
    out
}

/// The kernel's answer for a CAN controller in error-warning (`IFLA_LINKINFO`, `IFLA_INFO_DATA`,
/// `IFLA_CAN_STATE` 1, `IFLA_CAN_BERR_COUNTER` 96/0), made once before the count starts; each
/// read copies it, as the kernel's answer lands in the driver's buffer.
struct Answer(Vec<u8>);

impl LinkSource for Answer {
    fn get_link(&mut self, _name: &str, reply: &mut [u8]) -> std::io::Result<usize> {
        reply[..self.0.len()].copy_from_slice(&self.0);
        Ok(self.0.len())
    }
}

fn can_answer() -> Answer {
    let data = [
        attr(4, &1u32.to_ne_bytes()),
        attr(8, &[96u16.to_ne_bytes(), 0u16.to_ne_bytes()].concat()),
    ]
    .concat();
    let info = attr(1 << 15 | 2, &data);
    let body = attr(1 << 15 | 18, &info);
    let mut msg = Vec::new();
    msg.extend_from_slice(&((32 + body.len()) as u32).to_ne_bytes());
    msg.extend_from_slice(&16u16.to_ne_bytes());
    msg.extend_from_slice(&[0; 26]);
    msg.extend_from_slice(&body);
    Answer(msg)
}

#[test]
fn steady_state_read_allocates_nothing() {
    let dir = TempNet::new();
    let mut drv = LinuxNetdev::open_with(&dir.0, "can0", || Ok(Box::new(can_answer()))).unwrap();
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
    assert_eq!(last.can_state, CAN_STATE_ERROR_WARNING, "the CAN path ran");
    assert_eq!(last.can_tx_errors, 96);
}

#[test]
#[ignore]
#[allow(clippy::print_stdout)]
fn bench_steady_state_reads() {
    let dir = TempNet::new();
    let mut drv = LinuxNetdev::open_with(&dir.0, "can0", || Ok(Box::new(can_answer()))).unwrap();
    for _ in 0..500 {
        let _ = std::hint::black_box(drv.read().unwrap());
    }
    const ROUNDS: u64 = 20_000;
    let started = std::time::Instant::now();
    for _ in 0..ROUNDS {
        let _ = std::hint::black_box(drv.read().unwrap());
    }
    let ns = started.elapsed().as_nanos() as f64 / ROUNDS as f64;
    println!("linux-netdev (8 sysfs attrs + can): {ns:.1} ns/poll");
}
