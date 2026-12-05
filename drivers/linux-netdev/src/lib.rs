//! Zero-allocation Linux `/sys/class/net/<interface>` telemetry driver serving `system.netdev/1`.
//!
//! Covers Ethernet, USB NCM, Wi-Fi, loopback, and SocketCAN (`type == 280`, `ARPHRD_CAN`)
//! interfaces by pre-opening sysfs attribute handles at bind and seeking to offset 0 on each read.
//!
//! A CAN controller's state is not in sysfs. Linux gives it over the routing socket, as `ip
//! -details link show` reads it: the interface's link message, `IFLA_LINKINFO`, then
//! `IFLA_INFO_DATA` for `IFLA_CAN_STATE` (error-active, warning, passive, bus-off, stopped,
//! sleeping) and `IFLA_CAN_BERR_COUNTER` (the transmit and receive error counters), and
//! `IFLA_INFO_XSTATS` for the controller's statistics, whose `bus_off` counts the changes to bus-off.
//! The driver asks once per read, by the interface's name, into a buffer kept from bind, so a read
//! allocates nothing. The kernel sends the error counters only while the interface is up and only
//! for a controller whose driver keeps them; without them both read 0.
//!
//! The `can_*` items are described only for a CAN interface with a controller: one whose link
//! message has CAN data at bind. A virtual CAN interface (`vcan`, `vxcan`) has none, and other
//! interfaces are not CAN at all, so neither gets items that could only read 0.
//!
//! A CAN controller's health follows its state: error-active and sleeping are ok; error-warning,
//! error-passive, bus-off and stopped are degraded, with the reason in words (the counters are in
//! the items). A controller in error-passive with its transmit counter at 128 and no receive errors
//! is the controller with no other node to acknowledge its frames: its transmit counter stops at
//! 128 there, and the reason asks whether another node is on the bus.
//!
//! The state and counters ran on a board's CAN controllers on 2026-12-05
//! (`testing/board-runs/NETDEV-CAN.md`); the health rule is untested on board. The routing socket
//! itself is checked against this machine's kernel (`lemnos_linux_sys::rtnetlink`).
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

use lemnos_linux_sys::rtnetlink::{
    self, IFLA_INFO_DATA, IFLA_INFO_XSTATS, IFLA_LINKINFO, RouteSocket,
};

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
/// Room for one link message: a CAN interface's is under 2 KiB with its statistics.
const REPLY: usize = 8192;
/// `IFLA_CAN_STATE` inside `IFLA_INFO_DATA`: a `u32`, the kernel's `enum can_state`
/// (`include/uapi/linux/can/netlink.h`).
const IFLA_CAN_STATE: u16 = 4;
/// `IFLA_CAN_BERR_COUNTER`: `struct can_berr_counter { u16 txerr; u16 rxerr; }`.
const IFLA_CAN_BERR_COUNTER: u16 = 8;
/// Where `bus_off` sits in `struct can_device_stats` (six `u32`s: `bus_error`, `error_warning`,
/// `error_passive`, `bus_off`, `arbitration_lost`, `restarts`).
const XSTATS_BUS_OFF: usize = 12;

/// Where a CAN interface's link message comes from: the kernel's routing socket, or a test's
/// answers.
pub trait LinkSource: Send {
    /// The link message of the interface `name`, into `reply`; its length.
    ///
    /// # Errors
    ///
    /// As [`RouteSocket::get_link`].
    fn get_link(&mut self, name: &str, reply: &mut [u8]) -> io::Result<usize>;
}

impl LinkSource for RouteSocket {
    fn get_link(&mut self, name: &str, reply: &mut [u8]) -> io::Result<usize> {
        RouteSocket::get_link(self, name, reply)
    }
}

/// A CAN controller's readings, as one link message gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CanReading {
    state: u8,
    tx_errors: u32,
    rx_errors: u32,
    bus_off: u32,
}

/// The controller's readings in a link message, or `None` when it has no CAN data (not a CAN
/// controller: a virtual CAN interface, or no CAN interface at all).
fn parse_can_link(reply: &[u8]) -> Option<CanReading> {
    let info = rtnetlink::find(rtnetlink::link_attrs(reply), IFLA_LINKINFO)?;
    let data = rtnetlink::find(rtnetlink::attrs(info), IFLA_INFO_DATA)?;
    let state = rtnetlink::find(rtnetlink::attrs(data), IFLA_CAN_STATE)?;
    let state = <[u8; 4]>::try_from(state).ok().map(u32::from_ne_bytes)?;
    let (tx_errors, rx_errors) = rtnetlink::find(rtnetlink::attrs(data), IFLA_CAN_BERR_COUNTER)
        .and_then(|b| b.get(..4))
        .map_or((0, 0), |b| {
            (
                u32::from(u16::from_ne_bytes([b[0], b[1]])),
                u32::from(u16::from_ne_bytes([b[2], b[3]])),
            )
        });
    let bus_off = rtnetlink::find(rtnetlink::attrs(info), IFLA_INFO_XSTATS)
        .and_then(|b| b.get(XSTATS_BUS_OFF..XSTATS_BUS_OFF + 4))
        .map_or(0, |b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
    Some(CanReading {
        state: can_state_of(state),
        tx_errors,
        rx_errors,
        bus_off,
    })
}

/// The contract's code for the kernel's `enum can_state` (error-active is 0 there, 1 here).
fn can_state_of(kernel: u32) -> u8 {
    match kernel {
        0 => CAN_STATE_ERROR_ACTIVE,
        1 => CAN_STATE_ERROR_WARNING,
        2 => CAN_STATE_ERROR_PASSIVE,
        3 => CAN_STATE_BUS_OFF,
        4 => CAN_STATE_STOPPED,
        5 => CAN_STATE_SLEEPING,
        _ => CAN_STATE_UNKNOWN,
    }
}

/// Why a CAN controller in `reading`'s state is degraded; `None` when it is ok (error-active,
/// sleeping, or a state the kernel did not name).
fn can_health(reading: &CanReading) -> Option<&'static str> {
    match reading.state {
        CAN_STATE_ERROR_WARNING => Some(CAN_WARNING),
        CAN_STATE_ERROR_PASSIVE if reading.tx_errors == 128 && reading.rx_errors == 0 => {
            Some(CAN_PASSIVE_NO_ACK)
        }
        CAN_STATE_ERROR_PASSIVE if reading.rx_errors >= 128 => Some(CAN_PASSIVE_RX),
        CAN_STATE_ERROR_PASSIVE => Some(CAN_PASSIVE_TX),
        CAN_STATE_BUS_OFF => Some(CAN_BUS_OFF),
        CAN_STATE_STOPPED => Some(CAN_STOPPED),
        _ => None,
    }
}

/// A CAN controller's health reasons, one per degraded state.
pub const CAN_WARNING: &str =
    "error-warning: an error counter has reached 96; frames still go, but errors are piling up";
pub const CAN_PASSIVE_NO_ACK: &str =
    "error-passive: TX errors 128, no acknowledge seen; is another node on the bus?";
pub const CAN_PASSIVE_TX: &str =
    "error-passive: TX errors past 128; the controller's frames are failing on the bus";
pub const CAN_PASSIVE_RX: &str =
    "error-passive: RX errors past 128; noise on the bus, or a bit rate that differs?";
pub const CAN_BUS_OFF: &str =
    "bus-off: too many TX errors; the controller is off the bus until it is restarted";
pub const CAN_STOPPED: &str = "stopped: the controller is not on the bus (its interface is down)";

/// A CAN interface's controller, asked over the routing socket at each read.
struct Can {
    links: Box<dyn LinkSource>,
    name: String,
    reply: Box<[u8; REPLY]>,
    /// The last read could not get the controller's state.
    failed: bool,
    /// What the last read that got it said.
    last: CanReading,
}

impl Can {
    fn read(&mut self) -> CanReading {
        let reading = self
            .links
            .get_link(&self.name, &mut self.reply[..])
            .ok()
            .and_then(|len| parse_can_link(&self.reply[..len]));
        self.failed = reading.is_none();
        self.last = reading.unwrap_or_default();
        self.last
    }
}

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
    /// The controller of a CAN interface that has one at bind; `None` for any other interface.
    can: Option<Can>,
    buf: [u8; SMALL],
    location: String,
    read_failed: bool,
}

impl LinuxNetdev {
    /// Opens interface sysfs files under `sys_net/<interface>`, and for a CAN interface the
    /// kernel's routing socket.
    ///
    /// # Errors
    ///
    /// `NO_DEVICE` when the interface's `operstate` or `type` can't be opened; `IO` when a CAN
    /// interface's routing socket can't be opened.
    pub fn open(sys_net: &Path, interface: &str) -> Result<Self> {
        Self::open_with(sys_net, interface, || {
            RouteSocket::open()
                .map(|s| Box::new(s) as Box<dyn LinkSource>)
                .map_err(|_| Status::IO)
        })
    }

    /// [`LinuxNetdev::open`] with the link messages of a CAN interface from `links` (tests and
    /// alloc proofs give their own answers). `links` is called only for a CAN interface.
    ///
    /// # Errors
    ///
    /// As [`LinuxNetdev::open`], and whatever `links` returns.
    pub fn open_with(
        sys_net: &Path,
        interface: &str,
        links: impl FnOnce() -> Result<Box<dyn LinkSource>>,
    ) -> Result<Self> {
        let dir = sys_net.join(interface);
        let operstate = File::open(dir.join("operstate")).map_err(|_| Status::NO_DEVICE)?;
        let mut if_type_file = File::open(dir.join("type")).map_err(|_| Status::NO_DEVICE)?;
        let stats = dir.join("statistics");
        let mut buf = [0; SMALL];
        let is_can = read_u64(&mut if_type_file, &mut buf).ok() == Some(u64::from(ARPHRD_CAN));
        let can = if is_can {
            let mut can = Can {
                links: links()?,
                name: interface.to_string(),
                reply: Box::new([0; REPLY]),
                failed: false,
                last: CanReading::default(),
            };
            // A virtual CAN interface has no controller, and so no CAN data: no `can_*` items.
            // An interface whose link message can't be read now is taken to have one: its items
            // read unknown, and its health says why, until the kernel answers.
            match can.links.get_link(interface, &mut can.reply[..]) {
                Ok(len) if parse_can_link(&can.reply[..len]).is_none() => None,
                _ => Some(can),
            }
        } else {
            None
        };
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
            can,
            buf,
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

        let can = match self.can.as_mut() {
            Some(can) if is_can => can.read(),
            _ => CanReading::default(),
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
            can_state: can.state,
            can_tx_errors: can.tx_errors,
            can_rx_errors: can.rx_errors,
            can_bus_off: can.bus_off,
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
        } else if self.can.as_ref().is_some_and(|can| can.failed) {
            Health::Degraded("the CAN controller's state could not be read over the routing socket")
        } else if let Some(why) = self.can.as_ref().and_then(|can| can_health(&can.last)) {
            Health::Degraded(why)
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
        ] {
            out.add(Item::value(name, READ).dimensionless().field(name).step(1));
        }
        // Only a CAN controller has these: anywhere else they could only read 0.
        if self.can.is_some() {
            for name in ["can_state", "can_tx_errors", "can_rx_errors", "can_bus_off"] {
                out.add(Item::value(name, READ).dimensionless().field(name).step(1));
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_core::ConfigValue;
    use lemnos_core::Description;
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

    /// A nested attribute (`NLA_F_NESTED` set, as the kernel sets it).
    fn nested(kind: u16, parts: &[Vec<u8>]) -> Vec<u8> {
        attr(1 << 15 | kind, &parts.concat())
    }

    /// An `RTM_NEWLINK` answer, as the kernel sends it: header, `ifinfomsg`, then `attrs`.
    fn link_message(attrs: &[Vec<u8>]) -> Vec<u8> {
        let body = attrs.concat();
        let mut out = Vec::new();
        out.extend_from_slice(&((32 + body.len()) as u32).to_ne_bytes());
        out.extend_from_slice(&16u16.to_ne_bytes()); // RTM_NEWLINK
        out.extend_from_slice(&[0; 10]); // flags, sequence, port
        out.extend_from_slice(&[0; 16]); // ifinfomsg
        out.extend_from_slice(&body);
        out
    }

    /// A CAN controller's link message: `state` (the kernel's `enum can_state`), its error
    /// counters when given, and `can_device_stats` with `bus_off` changes.
    fn can_link(state: u32, berr: Option<(u16, u16)>, bus_off: u32) -> Vec<u8> {
        let mut data = vec![
            attr(1, &[0; 32]), // IFLA_CAN_BITTIMING, which comes first and is skipped
            attr(IFLA_CAN_STATE, &state.to_ne_bytes()),
        ];
        if let Some((tx, rx)) = berr {
            data.push(attr(
                IFLA_CAN_BERR_COUNTER,
                &[tx.to_ne_bytes(), rx.to_ne_bytes()].concat(),
            ));
        }
        let mut stats = [0u32; 6];
        stats[0] = 77; // bus_error: not bus_off
        stats[3] = bus_off;
        let stats: Vec<u8> = stats.iter().flat_map(|v| v.to_ne_bytes()).collect();
        link_message(&[
            attr(rtnetlink::IFLA_IFNAME, b"can0\0"),
            nested(
                IFLA_LINKINFO,
                &[
                    attr(rtnetlink::IFLA_INFO_KIND, b"can\0"),
                    nested(IFLA_INFO_DATA, &data),
                    attr(IFLA_INFO_XSTATS, &stats),
                ],
            ),
        ])
    }

    /// A virtual CAN interface's: its kind, and no CAN data.
    fn vcan_link() -> Vec<u8> {
        link_message(&[
            attr(rtnetlink::IFLA_IFNAME, b"vcan0\0"),
            nested(IFLA_LINKINFO, &[attr(rtnetlink::IFLA_INFO_KIND, b"vcan\0")]),
        ])
    }

    /// The kernel's answers as a test sets them: the next answer, or an errno. Checks the name
    /// asked for.
    /// The name a test expects to be asked by, and its next answer: the bytes, or an errno.
    type Held = (String, core::result::Result<Vec<u8>, i32>);

    #[derive(Clone)]
    struct FakeLinks(std::sync::Arc<std::sync::Mutex<Held>>);

    impl FakeLinks {
        fn new(name: &str, answer: Vec<u8>) -> Self {
            Self(std::sync::Arc::new(std::sync::Mutex::new((
                name.to_string(),
                Ok(answer),
            ))))
        }
        fn answer(&self, answer: core::result::Result<Vec<u8>, i32>) {
            self.0.lock().unwrap().1 = answer;
        }
        fn source(&self) -> impl FnOnce() -> Result<Box<dyn LinkSource>> {
            let me = self.clone();
            move || Ok(Box::new(me) as Box<dyn LinkSource>)
        }
    }

    impl LinkSource for FakeLinks {
        fn get_link(&mut self, name: &str, reply: &mut [u8]) -> io::Result<usize> {
            let held = self.0.lock().unwrap();
            assert_eq!(name, held.0, "asked by the interface's name");
            match &held.1 {
                Ok(bytes) => {
                    reply[..bytes.len()].copy_from_slice(bytes);
                    Ok(bytes.len())
                }
                Err(errno) => Err(io::Error::from_raw_os_error(*errno)),
            }
        }
    }

    fn can_sysfs(net: &FakeNet, name: &str) {
        net.write(&format!("{name}/operstate"), "up\n");
        net.write(&format!("{name}/type"), "280\n");
        net.write(&format!("{name}/carrier"), "1\n");
        net.write(&format!("{name}/speed"), "-1\n");
        net.write(&format!("{name}/mtu"), "72\n");
        net.write(&format!("{name}/statistics/rx_packets"), "1024\n");
    }

    fn can_items(drv: &LinuxNetdev) -> Vec<&'static str> {
        let mut out = Description::new();
        drv.describe(&mut out);
        out.items()
            .map(|item| item.name)
            .filter(|name| name.starts_with("can_"))
            .collect()
    }

    #[test]
    fn a_can_controllers_state_and_counters_come_from_its_link_message() {
        let net = FakeNet::new("can");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", can_link(1, Some((12, 4)), 1));
        let mut drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        let s = drv.read().unwrap();
        assert!(s.is_can);
        assert_eq!(s.if_type, ARPHRD_CAN);
        assert_eq!(s.speed_mbps, 0);
        assert_eq!(s.mtu, 72);
        assert_eq!(s.can_state, CAN_STATE_ERROR_WARNING);
        assert_eq!(s.can_tx_errors, 12);
        assert_eq!(s.can_rx_errors, 4);
        assert_eq!(s.can_bus_off, 1, "can_device_stats.bus_off, not bus_error");
        assert!(matches!(drv.health(), Health::Degraded(CAN_WARNING)));
        assert_eq!(
            can_items(&drv),
            ["can_state", "can_tx_errors", "can_rx_errors", "can_bus_off"]
        );

        // Each read asks again: the controller went bus-off.
        links.answer(Ok(can_link(3, Some((256, 0)), 2)));
        let s = drv.read().unwrap();
        assert_eq!(s.can_state, CAN_STATE_BUS_OFF);
        assert_eq!((s.can_tx_errors, s.can_bus_off), (256, 2));
    }

    #[test]
    fn every_kernel_can_state_has_its_code_and_others_are_unknown() {
        let net = FakeNet::new("states");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", can_link(0, None, 0));
        let mut drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        for (kernel, code) in [
            (0, CAN_STATE_ERROR_ACTIVE),
            (1, CAN_STATE_ERROR_WARNING),
            (2, CAN_STATE_ERROR_PASSIVE),
            (3, CAN_STATE_BUS_OFF),
            (4, CAN_STATE_STOPPED),
            (5, CAN_STATE_SLEEPING),
            (6, CAN_STATE_UNKNOWN),
        ] {
            links.answer(Ok(can_link(kernel, None, 0)));
            assert_eq!(drv.read().unwrap().can_state, code, "kernel state {kernel}");
        }
    }

    /// The kernel gives the error counters only while the interface is up, for a controller that
    /// keeps them: without them, the state still reads.
    #[test]
    fn a_stopped_controller_without_error_counters_still_reads_its_state() {
        let net = FakeNet::new("stopped");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", can_link(4, None, 0));
        let mut drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        let s = drv.read().unwrap();
        assert_eq!(s.can_state, CAN_STATE_STOPPED);
        assert_eq!((s.can_tx_errors, s.can_rx_errors), (0, 0));
        assert!(matches!(drv.health(), Health::Degraded(CAN_STOPPED)));
    }

    /// Health follows the state: error-active and sleeping are ok, and every other named state is
    /// degraded with its reason. Error-passive with TX at 128 and no RX errors is the lone node.
    #[test]
    fn a_can_controllers_health_follows_its_state() {
        let net = FakeNet::new("health");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", can_link(0, Some((0, 0)), 0));
        let mut drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        for (kernel, counters, want) in [
            (0, (0, 0), None),
            (1, (96, 0), Some(CAN_WARNING)),
            (2, (128, 0), Some(CAN_PASSIVE_NO_ACK)),
            (2, (136, 0), Some(CAN_PASSIVE_TX)),
            (2, (0, 128), Some(CAN_PASSIVE_RX)),
            (3, (256, 0), Some(CAN_BUS_OFF)),
            (4, (0, 0), Some(CAN_STOPPED)),
            (5, (0, 0), None),
            (6, (0, 0), None),
            (0, (3, 0), None),
        ] {
            links.answer(Ok(can_link(kernel, Some(counters), 0)));
            drv.read().unwrap();
            let health = drv.health();
            match want {
                None => assert!(
                    matches!(health, Health::Ok),
                    "{kernel} {counters:?}: {health:?}"
                ),
                Some(why) => assert!(
                    matches!(health, Health::Degraded(w) if w == why),
                    "{kernel} {counters:?}: {health:?}"
                ),
            }
        }
    }

    /// A virtual CAN interface has no controller: no `can_*` items, and nothing degraded.
    #[test]
    fn a_virtual_can_interface_has_no_can_items() {
        let net = FakeNet::new("vcan");
        can_sysfs(&net, "vcan0");
        let links = FakeLinks::new("vcan0", vcan_link());
        let mut drv = LinuxNetdev::open_with(&net.0, "vcan0", links.source()).unwrap();
        let s = drv.read().unwrap();
        assert!(s.is_can);
        assert_eq!(s.can_state, CAN_STATE_UNKNOWN);
        assert!(can_items(&drv).is_empty(), "{:?}", can_items(&drv));
        assert!(matches!(drv.health(), Health::Ok));
    }

    /// An interface that is not CAN gets no `can_*` items, and its routing socket is never
    /// opened.
    #[test]
    fn an_interface_that_is_not_can_has_no_can_items_and_no_routing_socket() {
        let net = FakeNet::new("eth-items");
        net.write("end0/operstate", "up\n");
        net.write("end0/type", "1\n");
        let drv = LinuxNetdev::open_with(&net.0, "end0", || panic!("no routing socket for end0"))
            .unwrap();
        assert!(can_items(&drv).is_empty(), "{:?}", can_items(&drv));
        let mut out = Description::new();
        drv.describe(&mut out);
        assert!(
            out.find("is_can").is_some(),
            "is_can is a real reading everywhere"
        );
    }

    /// The kernel refuses (or the socket fails): the state reads unknown and the health says why,
    /// and the next answer heals it. The items stay: the interface is a controller.
    #[test]
    fn a_refused_link_query_reads_unknown_and_degraded_until_the_kernel_answers() {
        let net = FakeNet::new("refused");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", can_link(0, Some((1, 2)), 0));
        let mut drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        links.answer(Err(19)); // ENODEV
        let s = drv.read().unwrap();
        assert_eq!(s.can_state, CAN_STATE_UNKNOWN);
        assert_eq!((s.can_tx_errors, s.can_rx_errors), (0, 0));
        assert!(matches!(drv.health(), Health::Degraded(why) if why.contains("routing socket")));
        assert_eq!(can_items(&drv).len(), 4);
        links.answer(Ok(can_link(0, Some((1, 2)), 0)));
        assert_eq!(drv.read().unwrap().can_state, CAN_STATE_ERROR_ACTIVE);
        assert!(matches!(drv.health(), Health::Ok));
    }

    /// A CAN interface whose link message can't be read at bind is taken to be a controller.
    #[test]
    fn a_can_interface_unreadable_at_bind_keeps_its_can_items() {
        let net = FakeNet::new("bind-refused");
        can_sysfs(&net, "can0");
        let links = FakeLinks::new("can0", Vec::new());
        links.answer(Err(16)); // EBUSY
        let drv = LinuxNetdev::open_with(&net.0, "can0", links.source()).unwrap();
        assert_eq!(can_items(&drv).len(), 4);
    }

    #[test]
    fn refuses_traversal_interface_name() {
        let entries = [("interface", ConfigValue::Str("../eth0"))];
        assert!(LinuxNetdev::check_config(&Config::new(&entries)).is_err());
    }
}
