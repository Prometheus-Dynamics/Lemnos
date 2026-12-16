//! End-to-end verification of a pure-userspace `owner = "host"` board running built-in drivers
//! (`system-identity` with `family`, `system-stats`, `thermal-zone`, `linux-storage`,
//! `linux-netdev`, `linux-usb`, `linux-iio-imu`, and `orientation`) against synthetic sysfs/proc
//! files, including graceful `Refusal::Absent` when no IIO IMU exists and when no NT4 server
//! answers for `nt4-imu`.

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use common::start_board;
use lemnos_client::{Client, DeviceHealth, DeviceState, Refusal};
use lemnos_sim::SimBoard;

struct TempSys(PathBuf);

impl TempSys {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("lemnos-host-owned-stack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.0.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, text).unwrap();
    }

    fn path(&self, rel: &str) -> String {
        self.0.join(rel).to_str().unwrap().to_owned()
    }
}

impl Drop for TempSys {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn pure_userspace_host_owned_stack_binds_and_absent_imus_refuse_cleanly() {
    let sys = TempSys::new();
    sys.write("cpuinfo", "Serial\t\t: 00000000abcdef12\n");
    sys.write("thermal_zone0/temp", "43250\n");
    sys.write(
        "sys_block/mmcblk0/stat",
        "10 0 2048 5 20 0 4096 10 0 12 15\n",
    );
    sys.write("sys_net/eth0/carrier", "1\n");
    sys.write("sys_net/eth0/operstate", "up\n");
    sys.write("sys_net/eth0/speed", "1000\n");
    sys.write("sys_net/eth0/type", "1\n");
    sys.write("sys_net/eth0/statistics/rx_bytes", "100\n");
    sys.write("sys_net/eth0/statistics/tx_bytes", "200\n");
    sys.write("sys_net/eth0/statistics/rx_packets", "1\n");
    sys.write("sys_net/eth0/statistics/tx_packets", "2\n");
    sys.write("sys_net/eth0/statistics/rx_errors", "0\n");
    sys.write("sys_net/eth0/statistics/tx_errors", "0\n");
    sys.write("sys_net/eth0/statistics/rx_dropped", "0\n");
    sys.write("sys_net/eth0/statistics/tx_dropped", "0\n");
    sys.write("sys_usb/1-1/idVendor", "1d6b\n");
    sys.write("sys_usb/1-1/idProduct", "0002\n");
    sys.write("sys_usb/1-1/speed", "480\n");
    sys.write("iio/iio:device0/name", "test-imu\n");
    sys.write("iio/iio:device0/in_accel_x_input", "0.0\n");
    sys.write("iio/iio:device0/in_accel_y_input", "0.0\n");
    sys.write("iio/iio:device0/in_accel_z_input", "9.80665\n");
    sys.write("iio/iio:device0/in_anglvel_x_input", "0.0\n");
    sys.write("iio/iio:device0/in_anglvel_y_input", "0.0\n");
    sys.write("iio/iio:device0/in_anglvel_z_input", "0.0\n");
    fs::create_dir_all(sys.0.join("iio_empty")).unwrap();
    // A port nothing listens on: bind a listener and drop it.
    let no_nt4 = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();

    let board = format!(
        r#"[[devices]]
id = "identity"
driver = "system-identity"
owner = "host"
config = {{ family = "host-family", name = "Host Controller", serial = "cpuinfo", serial_path = "{cpuinfo}", data = "{data}" }}

[[devices]]
id = "stats"
driver = "system-stats"
owner = "host"

[[devices]]
id = "cpu-temp"
driver = "thermal-zone"
owner = "host"
config = {{ path = "{thermal}" }}

[[devices]]
id = "storage"
driver = "linux-storage"
owner = "host"
config = {{ path = "{root}", block_device = "mmcblk0", sys_block = "{sys_block}" }}

[[devices]]
id = "eth0"
driver = "linux-netdev"
owner = "host"
config = {{ interface = "eth0", sys_net = "{sys_net}" }}

[[devices]]
id = "usb"
driver = "linux-usb"
owner = "host"
config = {{ sys_usb = "{sys_usb}" }}

[[devices]]
id = "imu"
driver = "linux-iio-imu"
owner = "host"
config = {{ sys_iio = "{iio}" }}

[[devices]]
id = "orientation"
driver = "orientation"
owner = "host"
uses = {{ accel = "imu", gyro = "imu" }}
config = {{ mode = "6axis", auto_gyro_bias = true }}

[[devices]]
id = "missing-imu"
driver = "linux-iio-imu"
owner = "host"
config = {{ sys_iio = "{iio_empty}" }}

[[devices]]
id = "missing-nt4-imu"
driver = "nt4-imu"
owner = "host"
config = {{ server = "{no_nt4}", topic = "/imu/data", accel_unit = "g", gyro_unit = "deg/s" }}
"#,
        cpuinfo = sys.path("cpuinfo"),
        data = sys.path("no-data"),
        thermal = sys.path("thermal_zone0"),
        root = sys.0.to_str().unwrap(),
        sys_block = sys.path("sys_block"),
        sys_net = sys.path("sys_net"),
        sys_usb = sys.path("sys_usb"),
        iio = sys.path("iio"),
        iio_empty = sys.path("iio_empty"),
    );

    let running = start_board(&board, lemnosd::builtin::drivers(), SimBoard::new(), None);
    let client = Client::connect(&running.socket, "host-owned-test").expect("connect");

    let expected_running = [
        "identity",
        "stats",
        "cpu-temp",
        "storage",
        "eth0",
        "usb",
        "imu",
        "orientation",
    ];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let list = client.list().expect("list");
        let ready = expected_running.iter().all(|name| {
            list.iter()
                .any(|d| d.name == *name && d.state == DeviceState::Running)
        });
        let absent = ["missing-imu", "missing-nt4-imu"].iter().all(|name| {
            list.iter().any(|d| {
                d.name == *name
                    && d.state == DeviceState::BackingOff
                    && d.refusal == Refusal::ABSENT
            })
        });
        if ready && absent {
            for name in [
                "identity", "stats", "cpu-temp", "storage", "eth0", "usb", "imu",
            ] {
                let d = list.iter().find(|d| d.name == name).unwrap();
                assert_eq!(d.health, DeviceHealth::Ok, "{name} health");
            }
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for host-owned stack; list was: {list:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Verify `system-identity` reports the configured family fact.
    let mut id_handle = client
        .open_tag("identity", "system.identity/1")
        .expect("open identity");
    let mut reply = [0u8; 256];
    let n = client
        .call(
            &mut id_handle,
            2,
            &(reply.len() as u32).to_le_bytes(),
            &mut reply,
        )
        .expect("call family");
    assert_eq!(&reply[..n], b"host-family");
}
