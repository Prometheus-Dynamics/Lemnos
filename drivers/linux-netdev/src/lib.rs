//! Zero-allocation Linux `/sys/class/net/<interface>` telemetry driver serving `system.netdev/1`.
//!
//! Covers Ethernet, USB NCM, Wi-Fi, loopback, and SocketCAN (`type == 280`, `ARPHRD_CAN`)
//! interfaces by pre-opening sysfs attribute handles at bind and seeking to offset 0 on each read.
//!
//! Settings from the device's `config` in the board file:
//!
//! - `interface` (string, required): network interface name, for example `"eth0"`, `"can0"`, or
//!   `"usb0"`.
//! - `sys_net` (string, optional): sysfs net class root (default `"/sys/class/net"`).

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use lemnos_contract_system_netdev::{
    ARPHRD_CAN, CAN_STATE_BUS_OFF, CAN_STATE_ERROR_ACTIVE, CAN_STATE_ERROR_PASSIVE,
    CAN_STATE_ERROR_WARNING, CAN_STATE_SLEEPING, CAN_STATE_STOPPED, CAN_STATE_UNKNOWN, NetdevStats,
    OPERSTATE_DORMANT, OPERSTATE_DOWN, OPERSTATE_LOWERLAYERDOWN, OPERSTATE_NOTPRESENT,
    OPERSTATE_TESTING, OPERSTATE_UNKNOWN, OPERSTATE_UP, SystemNetdev,
};
use lemnos_core::{
    Config, ConfigError, Description, Health, HostOwned, Item, Key, Kind, Lifecycle, MethodId,
    Reading, RefusalKind, Result, Status, driver,
};

const READ: MethodId = MethodId {
    contract: 0,
    method: 1,
};

const DEFAULT_SYS_NET: &str = "/sys/class/net";
const SMALL: usize = 64;

const KEYS: &[Key] = &[
    Key::required("interface", Kind::Str),
    Key::optional("sys_net", Kind::Str),
];

/// Linux `/sys/class/net/<interface>` driver serving `system.netdev/1`.
#[driver("linux-netdev", provides = [SystemNetdev])]
pub struct LinuxNetdev {
    operstate: File,
    if_type_file: File,
    carrier: Option<File>,
    speed: Option<File>,
    mtu: Option<File>,
    tx_queue_len: Option<File>,
    rx_bytes: Option<File>,
    tx_bytes: Option<File>,
    rx_packets: Option<File>,
    tx_packets: Option<File>,
    rx_errors: Option<File>,
    tx_errors: Option<File>,
    rx_dropped: Option<File>,
    tx_dropped: Option<File>,
    can_state: Option<File>,
    can_tx_errors: Option<File>,
    can_rx_errors: Option<File>,
    can_bus_off: Option<File>,
    buf: [u8; SMALL],
    location: String,
    read_failed: bool,
}

impl LinuxNetdev {
    /// Opens interface sysfs files under `sys_net/<interface>` directly for tests and alloc proofs.
    pub fn open(sys_net: &Path, interface: &str) -> Result<Self> {
        let dir = sys_net.join(interface);
        let operstate = File::open(dir.join("operstate")).map_err(|_| Status::NO_DEVICE)?;
        let if_type_file = File::open(dir.join("type")).map_err(|_| Status::NO_DEVICE)?;
        let stats = dir.join("statistics");
        Ok(Self {
            operstate,
            if_type_file,
            carrier: File::open(dir.join("carrier")).ok(),
            speed: File::open(dir.join("speed")).ok(),
            mtu: File::open(dir.join("mtu")).ok(),
            tx_queue_len: File::open(dir.join("tx_queue_len")).ok(),
            rx_bytes: File::open(stats.join("rx_bytes")).ok(),
            tx_bytes: File::open(stats.join("tx_bytes")).ok(),
            rx_packets: File::open(stats.join("rx_packets")).ok(),
            tx_packets: File::open(stats.join("tx_packets")).ok(),
            rx_errors: File::open(stats.join("rx_errors")).ok(),
            tx_errors: File::open(stats.join("tx_errors")).ok(),
            rx_dropped: File::open(stats.join("rx_dropped")).ok(),
            tx_dropped: File::open(stats.join("tx_dropped")).ok(),
            can_state: File::open(dir.join("can_state")).ok(),
            can_tx_errors: File::open(dir.join("tx_err"))
                .or_else(|_| File::open(dir.join("can_tx_errors")))
                .ok(),
            can_rx_errors: File::open(dir.join("rx_err"))
                .or_else(|_| File::open(dir.join("can_rx_errors")))
                .ok(),
            can_bus_off: File::open(dir.join("bus_off"))
                .or_else(|_| File::open(dir.join("can_bus_off")))
                .ok(),
            buf: [0; SMALL],
            location: dir.display().to_string(),
            read_failed: false,
        })
    }

    fn read_inner(&mut self) -> Result<NetdevStats> {
        let operstate = parse_operstate(read_str(&mut self.operstate, &mut self.buf)?);
        let if_type = read_u64(&mut self.if_type_file, &mut self.buf)? as u16;
        let is_can = if_type == ARPHRD_CAN;

        // Linux returns EINVAL for `carrier` while the interface is administratively down, and
        // EINVAL or `-1` for `speed` on virtual, wireless, CAN, or down links.
        let carrier = self
            .carrier
            .as_mut()
            .and_then(|f| read_i64(f, &mut self.buf).ok())
            .is_some_and(|v| v == 1);
        let speed_mbps = self
            .speed
            .as_mut()
            .and_then(|f| read_i64(f, &mut self.buf).ok())
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let mtu = opt_u32(&mut self.mtu, &mut self.buf);
        let tx_queue_len = opt_u32(&mut self.tx_queue_len, &mut self.buf);

        let rx_bytes = opt_u64(&mut self.rx_bytes, &mut self.buf);
        let tx_bytes = opt_u64(&mut self.tx_bytes, &mut self.buf);
        let rx_packets = opt_u64(&mut self.rx_packets, &mut self.buf);
        let tx_packets = opt_u64(&mut self.tx_packets, &mut self.buf);
        let rx_errors = opt_u64(&mut self.rx_errors, &mut self.buf);
        let tx_errors = opt_u64(&mut self.tx_errors, &mut self.buf);
        let rx_dropped = opt_u64(&mut self.rx_dropped, &mut self.buf);
        let tx_dropped = opt_u64(&mut self.tx_dropped, &mut self.buf);

        let (can_state, can_tx_errors, can_rx_errors, can_bus_off) = if is_can {
            let st = self
                .can_state
                .as_mut()
                .and_then(|f| read_str(f, &mut self.buf).ok())
                .map(parse_can_state)
                .unwrap_or(CAN_STATE_UNKNOWN);
            (
                st,
                opt_u32(&mut self.can_tx_errors, &mut self.buf),
                opt_u32(&mut self.can_rx_errors, &mut self.buf),
                opt_u32(&mut self.can_bus_off, &mut self.buf),
            )
        } else {
            (CAN_STATE_UNKNOWN, 0, 0, 0)
        };

        Ok(NetdevStats {
            operstate,
            carrier,
            if_type,
            speed_mbps,
            mtu,
            tx_queue_len,
            rx_bytes,
            tx_bytes,
            rx_packets,
            tx_packets,
            rx_errors,
            tx_errors,
            rx_dropped,
            tx_dropped,
            is_can,
            can_state,
            can_tx_errors,
            can_rx_errors,
            can_bus_off,
        })
    }
}

impl Lifecycle for LinuxNetdev {
    type Needs = LinuxNetdevNeeds;
    const HOST_OWNED: HostOwned = HostOwned::ReadsOnly;

    fn check_config<'a>(cfg: &Config<'a>) -> core::result::Result<(), ConfigError<'a>> {
        cfg.check_keys(KEYS)?;
        match cfg.str("interface") {
            Some(iface)
                if !iface.is_empty() && !iface.contains('/') && iface != "." && iface != ".." => {}
            _ => {
                return Err(ConfigError::new(
                    "interface",
                    "must be a plain network interface name",
                ));
            }
        }
        if cfg.str("sys_net").is_some_and(str::is_empty) {
            return Err(ConfigError::new("sys_net", "must not be empty"));
        }
        Ok(())
    }

    fn start(_needs: LinuxNetdevNeeds, cfg: &Config<'_>) -> Result<Self> {
        let iface = cfg.str("interface").ok_or(Status::INVALID_ARGUMENT)?;
        let sys_net = Path::new(cfg.str("sys_net").unwrap_or(DEFAULT_SYS_NET));
        let dir = sys_net.join(iface);
        if !dir.is_dir() {
            return Err(cfg.refuse(
                Status::NO_DEVICE,
                RefusalKind::Absent,
                format_args!("no network interface at {}", dir.display()),
            ));
        }
        Self::open(sys_net, iface).map_err(|status| {
            cfg.refuse(
                status,
                RefusalKind::Failed,
                format_args!(
                    "cannot open network interface attributes under {}",
                    dir.display()
                ),
            )
        })
    }

    fn health(&self) -> Health {
        if self.read_failed {
            Health::Degraded("netdev stats read failed")
        } else {
            Health::Ok
        }
    }

    fn describe(&self, out: &mut Description) {
        out.set_location(&self.location);
        for name in ["carrier", "is_can"] {
            out.add(
                Item::value(name, READ)
                    .dimensionless()
                    .field(name)
                    .reading(Reading::Switch),
            );
        }
        for name in [
            "operstate",
            "if_type",
            "speed_mbps",
            "mtu",
            "tx_queue_len",
            "rx_bytes",
            "tx_bytes",
            "rx_packets",
            "tx_packets",
            "rx_errors",
            "tx_errors",
            "rx_dropped",
            "tx_dropped",
            "can_state",
            "can_tx_errors",
            "can_rx_errors",
            "can_bus_off",
        ] {
            out.add(Item::value(name, READ).dimensionless().field(name).step(1));
        }
    }
}

impl SystemNetdev for LinuxNetdev {
    fn read(&mut self) -> Result<NetdevStats> {
        match self.read_inner() {
            Ok(stats) => {
                self.read_failed = false;
                Ok(stats)
            }
            Err(status) => {
                self.read_failed = true;
                Err(status)
            }
        }
    }
}

fn read_str<'a>(file: &mut File, buf: &'a mut [u8; SMALL]) -> Result<&'a str> {
    file.seek(SeekFrom::Start(0)).map_err(|_| Status::IO)?;
    let mut total = 0usize;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(Status::IO),
        }
    }
    if total == 0 || total == buf.len() {
        return Err(Status::IO);
    }
    Ok(core::str::from_utf8(&buf[..total])
        .map_err(|_| Status::IO)?
        .trim())
}

fn read_i64(file: &mut File, buf: &mut [u8; SMALL]) -> Result<i64> {
    read_str(file, buf)?.parse::<i64>().map_err(|_| Status::IO)
}

fn read_u64(file: &mut File, buf: &mut [u8; SMALL]) -> Result<u64> {
    read_str(file, buf)?.parse::<u64>().map_err(|_| Status::IO)
}

fn opt_u64(file: &mut Option<File>, buf: &mut [u8; SMALL]) -> u64 {
    file.as_mut()
        .and_then(|f| read_u64(f, buf).ok())
        .unwrap_or(0)
}

fn opt_u32(file: &mut Option<File>, buf: &mut [u8; SMALL]) -> u32 {
    file.as_mut()
        .and_then(|f| read_u64(f, buf).ok())
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0)
}

fn parse_operstate(text: &str) -> u8 {
    match text {
        "up" => OPERSTATE_UP,
        "down" => OPERSTATE_DOWN,
        "lowerlayerdown" => OPERSTATE_LOWERLAYERDOWN,
        "dormant" => OPERSTATE_DORMANT,
        "testing" => OPERSTATE_TESTING,
        "notpresent" => OPERSTATE_NOTPRESENT,
        _ => OPERSTATE_UNKNOWN,
    }
}

fn parse_can_state(text: &str) -> u8 {
    match text {
        "ERROR-ACTIVE" | "error-active" | "0" => CAN_STATE_ERROR_ACTIVE,
        "ERROR-WARNING" | "error-warning" | "1" => CAN_STATE_ERROR_WARNING,
        "ERROR-PASSIVE" | "error-passive" | "2" => CAN_STATE_ERROR_PASSIVE,
        "BUS-OFF" | "bus-off" | "3" => CAN_STATE_BUS_OFF,
        "STOPPED" | "stopped" | "4" => CAN_STATE_STOPPED,
        "SLEEPING" | "sleeping" | "5" => CAN_STATE_SLEEPING,
        _ => CAN_STATE_UNKNOWN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    struct FakeNet(PathBuf);

    impl FakeNet {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "lemnos-linux-netdev-{label}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, text: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, text).unwrap();
        }
    }

    impl Drop for FakeNet {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_ethernet_interface_state_and_counters() {
        let net = FakeNet::new("eth");
        net.write("end0/operstate", "up\n");
        net.write("end0/type", "1\n");
        net.write("end0/carrier", "1\n");
        net.write("end0/speed", "1000\n");
        net.write("end0/mtu", "1500\n");
        net.write("end0/tx_queue_len", "1000\n");
        net.write("end0/statistics/rx_bytes", "100000\n");
        net.write("end0/statistics/tx_bytes", "200000\n");
        net.write("end0/statistics/rx_packets", "500\n");
        net.write("end0/statistics/tx_packets", "600\n");
        net.write("end0/statistics/rx_errors", "1\n");
        net.write("end0/statistics/tx_errors", "0\n");
        net.write("end0/statistics/rx_dropped", "2\n");
        net.write("end0/statistics/tx_dropped", "0\n");

        let root = net.0.to_str().unwrap();
        let entries = [
            ("interface", ConfigValue::Str("end0")),
            ("sys_net", ConfigValue::Str(root)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        LinuxNetdev::check_config(&cfg).unwrap();
        let mut drv = LinuxNetdev::start(LinuxNetdevNeeds {}, &cfg).unwrap();
        let s = drv.read().unwrap();
        assert_eq!(s.operstate, OPERSTATE_UP);
        assert!(s.carrier);
        assert_eq!(s.if_type, 1);
        assert!(!s.is_can);
        assert_eq!(s.speed_mbps, 1000);
        assert_eq!(s.mtu, 1500);
        assert_eq!(s.rx_bytes, 100_000);
        assert_eq!(s.tx_bytes, 200_000);
        assert_eq!(s.rx_packets, 500);
        assert_eq!(s.tx_packets, 600);
        assert_eq!(s.rx_errors, 1);
        assert_eq!(s.rx_dropped, 2);
        assert_eq!(s.can_state, CAN_STATE_UNKNOWN);
        assert!(matches!(drv.health(), Health::Ok));
    }

    #[test]
    fn reads_socketcan_interface_with_arphrd_can_and_negative_speed() {
        let net = FakeNet::new("can");
        net.write("can0/operstate", "up\n");
        net.write("can0/type", "280\n");
        net.write("can0/carrier", "1\n");
        net.write("can0/speed", "-1\n");
        net.write("can0/mtu", "72\n");
        net.write("can0/tx_queue_len", "64\n");
        net.write("can0/statistics/rx_bytes", "8192\n");
        net.write("can0/statistics/tx_bytes", "4096\n");
        net.write("can0/statistics/rx_packets", "1024\n");
        net.write("can0/statistics/tx_packets", "512\n");
        net.write("can0/can_state", "ERROR-WARNING\n");
        net.write("can0/tx_err", "12\n");
        net.write("can0/rx_err", "4\n");
        net.write("can0/bus_off", "1\n");

        let root = net.0.to_str().unwrap();
        let entries = [
            ("interface", ConfigValue::Str("can0")),
            ("sys_net", ConfigValue::Str(root)),
        ];
        let cfg = Config::new(&entries).for_host_owned();
        let mut drv = LinuxNetdev::start(LinuxNetdevNeeds {}, &cfg).unwrap();
        let s = drv.read().unwrap();
        assert!(s.is_can);
        assert_eq!(s.if_type, ARPHRD_CAN);
        assert_eq!(s.speed_mbps, 0);
        assert_eq!(s.mtu, 72);
        assert_eq!(s.can_state, CAN_STATE_ERROR_WARNING);
        assert_eq!(s.can_tx_errors, 12);
        assert_eq!(s.can_rx_errors, 4);
        assert_eq!(s.can_bus_off, 1);
    }

    #[test]
    fn refuses_traversal_interface_name() {
        let entries = [("interface", ConfigValue::Str("../eth0"))];
        assert!(LinuxNetdev::check_config(&Config::new(&entries)).is_err());
    }
}
