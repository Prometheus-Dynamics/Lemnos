//! Generic zero-allocation `#![no_std]` network link contract.
//!
//! [`NetLink`] (and its opt-in `feature = "async"` [`AsyncNetLink`] twin) provides
//! board-agnostic link status snapshots, IPv4 address configuration, traffic counters, and
//! [`McuDeviceRegistry`] metric synchronization without heap allocation, floating-point
//! arithmetic, or 64-bit division.

#![no_std]
#![forbid(unsafe_code)]

use lemnos_contract_mcu_registry::{DeviceEntry, DeviceHealth, McuDeviceRegistry, MetricKey};
pub use lemnos_core::{Result, Status};

/// Physical or logical transport backing a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LinkTransport {
    /// Reduced Media-Independent Interface Ethernet MAC/PHY link.
    EthernetRmii,
    /// USB Communications Device Class Network Control Model link.
    UsbCdcNcm,
    /// Wi-Fi station (client) interface.
    WifiSta,
    /// Wi-Fi access point interface.
    WifiAp,
    /// Framed IP tunnel carried over a USB UART bridge.
    UsbUartTunnel,
}

impl LinkTransport {
    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EthernetRmii => "ethernet_rmii",
            Self::UsbCdcNcm => "usb_cdc_ncm",
            Self::WifiSta => "wifi_sta",
            Self::WifiAp => "wifi_ap",
            Self::UsbUartTunnel => "usb_uart_tunnel",
        }
    }
}

/// Operational carrier state of a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LinkState {
    /// Carrier is absent or the link is administratively down.
    #[default]
    Down,
    /// Link is performing auto-negotiation, association, or address acquisition.
    Negotiating,
    /// Link is up and ready to pass traffic.
    Up,
}

impl LinkState {
    /// Canonical lowercase wire name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Down => "down",
            Self::Negotiating => "negotiating",
            Self::Up => "up",
        }
    }

    /// Returns `true` when the link is in [`LinkState::Up`].
    pub const fn is_up(self) -> bool {
        matches!(self, Self::Up)
    }
}

/// Four-octet IPv4 address in network byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    /// Unspecified address (`0.0.0.0`).
    pub const UNSPECIFIED: Self = Self([0, 0, 0, 0]);

    /// Loopback address (`127.0.0.1`).
    pub const LOOPBACK: Self = Self([127, 0, 0, 1]);

    /// Constructs an IPv4 address from four octets (`a.b.c.d`).
    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }

    /// Returns the four octets in network byte order.
    pub const fn octets(self) -> [u8; 4] {
        self.0
    }

    /// Returns `true` when all four octets are zero (`0.0.0.0`).
    pub const fn is_unspecified(self) -> bool {
        self.0[0] == 0 && self.0[1] == 0 && self.0[2] == 0 && self.0[3] == 0
    }

    /// Packs the address into a big-endian `u32`.
    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    /// Unpacks a big-endian `u32` into an IPv4 address.
    pub const fn from_u32(v: u32) -> Self {
        Self(v.to_be_bytes())
    }

    /// Converts a CIDR prefix length (`0..=32`) into an IPv4 subnet mask.
    ///
    /// Returns `Err(Status::INVALID_ARGUMENT)` when `prefix_len > 32`.
    pub const fn netmask_from_prefix(prefix_len: u8) -> Result<Self> {
        if prefix_len > 32 {
            return Err(Status::INVALID_ARGUMENT);
        }
        let mask = if prefix_len == 0 {
            0
        } else {
            u32::MAX << (32 - prefix_len)
        };
        Ok(Self::from_u32(mask))
    }
}

/// IPv4 address provisioning configuration for a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Ipv4Config {
    /// Acquire IPv4 address, prefix length, gateway, and DNS via DHCP.
    #[default]
    Dhcp,
    /// Configure a static IPv4 address and prefix length with optional gateway and DNS server.
    Static {
        /// Assigned unicast IPv4 address (must not be `0.0.0.0`).
        addr: Ipv4Addr,
        /// Subnet prefix length in bits (`0..=32`).
        prefix_len: u8,
        /// Optional default gateway IPv4 address.
        gateway: Option<Ipv4Addr>,
        /// Optional DNS resolver IPv4 address.
        dns: Option<Ipv4Addr>,
    },
}

impl Ipv4Config {
    /// Validates the IPv4 configuration.
    ///
    /// Rejects [`Ipv4Config::Static`] entries whose `prefix_len > 32` or whose `addr` is
    /// [`Ipv4Addr::UNSPECIFIED`] with `Err(Status::INVALID_ARGUMENT)`.
    pub const fn validate(self) -> Result<Self> {
        match self {
            Self::Dhcp => Ok(self),
            Self::Static {
                addr, prefix_len, ..
            } => {
                if prefix_len > 32 || addr.is_unspecified() {
                    return Err(Status::INVALID_ARGUMENT);
                }
                Ok(self)
            }
        }
    }
}

/// Saturating transmit and receive traffic counters for a network link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct NetLinkCounters {
    /// Total transmitted bytes.
    pub tx_bytes: u64,
    /// Total received bytes.
    pub rx_bytes: u64,
    /// Total transmitted frames.
    pub tx_frames: u32,
    /// Total received frames.
    pub rx_frames: u32,
    /// Total transmit errors.
    pub tx_errors: u32,
    /// Total receive errors.
    pub rx_errors: u32,
}

impl NetLinkCounters {
    /// Returns a zeroed counter block usable in `const` and `static` contexts.
    pub const fn zero() -> Self {
        Self {
            tx_bytes: 0,
            rx_bytes: 0,
            tx_frames: 0,
            rx_frames: 0,
            tx_errors: 0,
            rx_errors: 0,
        }
    }

    /// Records one transmitted frame of `bytes` octets using saturating arithmetic.
    pub fn record_tx(&mut self, bytes: u32) {
        self.tx_bytes = self.tx_bytes.saturating_add(u64::from(bytes));
        self.tx_frames = self.tx_frames.saturating_add(1);
    }

    /// Records one received frame of `bytes` octets using saturating arithmetic.
    pub fn record_rx(&mut self, bytes: u32) {
        self.rx_bytes = self.rx_bytes.saturating_add(u64::from(bytes));
        self.rx_frames = self.rx_frames.saturating_add(1);
    }

    /// Increments the transmit error counter using saturating arithmetic.
    pub fn record_tx_error(&mut self) {
        self.tx_errors = self.tx_errors.saturating_add(1);
    }

    /// Increments the receive error counter using saturating arithmetic.
    pub fn record_rx_error(&mut self) {
        self.rx_errors = self.rx_errors.saturating_add(1);
    }

    /// Returns `tx_errors + rx_errors` using saturating arithmetic.
    pub const fn total_errors(self) -> u32 {
        self.tx_errors.saturating_add(self.rx_errors)
    }
}

/// Point-in-time snapshot of a network link's state, addressing, and counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NetLinkSnapshot {
    /// Stable resource identifier matching the device registry ID (for example `"eth0"`).
    pub id: &'static str,
    /// Underlying link transport type.
    pub transport: LinkTransport,
    /// Current carrier state.
    pub state: LinkState,
    /// Hardware MAC address when the transport has one.
    pub mac: Option<[u8; 6]>,
    /// Active link speed in megabits per second (`0` when down or unknown).
    pub speed_mbps: u16,
    /// `true` when operating in full-duplex mode.
    pub full_duplex: bool,
    /// Active IPv4 address when assigned.
    pub ipv4: Option<Ipv4Addr>,
    /// Active IPv4 subnet prefix length (`0..=32`).
    pub prefix_len: u8,
    /// Active IPv4 default gateway when assigned.
    pub gateway: Option<Ipv4Addr>,
    /// Configured IPv4 provisioning mode.
    pub config: Ipv4Config,
    /// Cumulative traffic and error counters.
    pub counters: NetLinkCounters,
}

impl NetLinkSnapshot {
    /// Creates an initial down-state snapshot with DHCP configuration and zeroed counters.
    pub const fn new(id: &'static str, transport: LinkTransport) -> Self {
        Self {
            id,
            transport,
            state: LinkState::Down,
            mac: None,
            speed_mbps: 0,
            full_duplex: false,
            ipv4: None,
            prefix_len: 0,
            gateway: None,
            config: Ipv4Config::Dhcp,
            counters: NetLinkCounters::zero(),
        }
    }

    /// Writes link health and standard metrics into `entry`.
    ///
    /// Maps [`LinkState::Up`] to [`DeviceHealth::Healthy`], [`LinkState::Negotiating`] to
    /// [`DeviceHealth::Degraded`], and [`LinkState::Down`] to [`DeviceHealth::Offline`], then
    /// updates [`MetricKey::LinkUp`], [`MetricKey::LinkSpeedMbps`],
    /// [`MetricKey::LinkFullDuplex`], and [`MetricKey::ErrorCount`] (clamping
    /// [`NetLinkCounters::total_errors`] to `i32::MAX`).
    pub fn sync_to_entry(&self, entry: &mut DeviceEntry) -> Result<()> {
        let health = match self.state {
            LinkState::Up => DeviceHealth::Healthy,
            LinkState::Negotiating => DeviceHealth::Degraded,
            LinkState::Down => DeviceHealth::Offline,
        };
        entry.set_health(health);
        entry.set_metric(MetricKey::LinkUp, i32::from(self.state.is_up()))?;
        entry.set_metric(MetricKey::LinkSpeedMbps, i32::from(self.speed_mbps))?;
        entry.set_metric(MetricKey::LinkFullDuplex, i32::from(self.full_duplex))?;
        let errors = self.counters.total_errors().min(i32::MAX as u32) as i32;
        entry.set_metric(MetricKey::ErrorCount, errors)?;
        Ok(())
    }

    /// Looks up `self.id` in `reg` and synchronizes health and link metrics into that entry.
    ///
    /// Returns `Err(Status::NOT_FOUND)` when no device with `self.id` is registered.
    pub fn sync_to_registry<const N: usize>(&self, reg: &mut McuDeviceRegistry<N>) -> Result<()> {
        let entry = reg.get_mut(self.id).ok_or(Status::NOT_FOUND)?;
        self.sync_to_entry(entry)
    }
}

/// Generic zero-allocation synchronous network link trait.
pub trait NetLink {
    /// Captures the current link state, addressing, and counter snapshot.
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot>;

    /// Applies a new IPv4 provisioning configuration to the link.
    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()>;
}

impl<L: NetLink + ?Sized> NetLink for &mut L {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        (**self).link_snapshot()
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        (**self).set_ipv4_config(config)
    }
}

/// Async twin of [`NetLink`] for asynchronous network stacks and drivers.
#[cfg(feature = "async")]
#[allow(async_fn_in_trait)]
pub trait AsyncNetLink {
    /// Async counterpart to [`NetLink::link_snapshot`].
    async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot>;

    /// Async counterpart to [`NetLink::set_ipv4_config`].
    async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()>;
}

#[cfg(feature = "async")]
impl<L: AsyncNetLink + ?Sized> AsyncNetLink for &mut L {
    async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot> {
        (**self).link_snapshot_async().await
    }

    async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()> {
        (**self).set_ipv4_config_async(config).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lemnos_contract_mcu_registry::{DeviceClass, DeviceDescriptor};

    struct DummyLink {
        snapshot: NetLinkSnapshot,
    }

    impl DummyLink {
        const fn new() -> Self {
            let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
            snap.state = LinkState::Up;
            snap.mac = Some([0x02, 0x00, 0x00, 0x12, 0x34, 0x56]);
            snap.speed_mbps = 100;
            snap.full_duplex = true;
            Self { snapshot: snap }
        }
    }

    impl NetLink for DummyLink {
        fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
            Ok(self.snapshot)
        }

        fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
            let valid = config.validate()?;
            self.snapshot.config = valid;
            match valid {
                Ipv4Config::Dhcp => {
                    self.snapshot.ipv4 = None;
                    self.snapshot.prefix_len = 0;
                    self.snapshot.gateway = None;
                }
                Ipv4Config::Static {
                    addr,
                    prefix_len,
                    gateway,
                    ..
                } => {
                    self.snapshot.ipv4 = Some(addr);
                    self.snapshot.prefix_len = prefix_len;
                    self.snapshot.gateway = gateway;
                }
            }
            Ok(())
        }
    }

    #[cfg(feature = "async")]
    impl AsyncNetLink for DummyLink {
        async fn link_snapshot_async(&mut self) -> Result<NetLinkSnapshot> {
            self.link_snapshot()
        }

        async fn set_ipv4_config_async(&mut self, config: Ipv4Config) -> Result<()> {
            self.set_ipv4_config(config)
        }
    }

    #[test]
    fn transport_and_state_wire_names() {
        assert_eq!(LinkTransport::EthernetRmii.as_str(), "ethernet_rmii");
        assert_eq!(LinkTransport::UsbCdcNcm.as_str(), "usb_cdc_ncm");
        assert_eq!(LinkTransport::WifiSta.as_str(), "wifi_sta");
        assert_eq!(LinkTransport::WifiAp.as_str(), "wifi_ap");
        assert_eq!(LinkTransport::UsbUartTunnel.as_str(), "usb_uart_tunnel");

        assert_eq!(LinkState::default(), LinkState::Down);
        assert_eq!(LinkState::Down.as_str(), "down");
        assert_eq!(LinkState::Negotiating.as_str(), "negotiating");
        assert_eq!(LinkState::Up.as_str(), "up");
        assert!(!LinkState::Down.is_up());
        assert!(!LinkState::Negotiating.is_up());
        assert!(LinkState::Up.is_up());
    }

    #[test]
    fn ipv4_addr_conversion_and_netmasks() {
        const ADDR: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 42);
        const PACKED: u32 = ADDR.to_u32();
        const UNPACKED: Ipv4Addr = Ipv4Addr::from_u32(PACKED);

        assert_eq!(ADDR.octets(), [192, 168, 1, 42]);
        assert_eq!(PACKED, 0xC0A8_012A);
        assert_eq!(UNPACKED, ADDR);
        assert!(!ADDR.is_unspecified());
        assert!(Ipv4Addr::UNSPECIFIED.is_unspecified());
        assert_eq!(Ipv4Addr::LOOPBACK, Ipv4Addr::new(127, 0, 0, 1));
        assert!(!Ipv4Addr::LOOPBACK.is_unspecified());

        assert_eq!(
            Ipv4Addr::netmask_from_prefix(0),
            Ok(Ipv4Addr::new(0, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(1),
            Ok(Ipv4Addr::new(128, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(8),
            Ok(Ipv4Addr::new(255, 0, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(16),
            Ok(Ipv4Addr::new(255, 255, 0, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(24),
            Ok(Ipv4Addr::new(255, 255, 255, 0))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(31),
            Ok(Ipv4Addr::new(255, 255, 255, 254))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(32),
            Ok(Ipv4Addr::new(255, 255, 255, 255))
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(33),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            Ipv4Addr::netmask_from_prefix(255),
            Err(Status::INVALID_ARGUMENT)
        );
    }

    #[test]
    fn ipv4_config_validation() {
        assert_eq!(Ipv4Config::default(), Ipv4Config::Dhcp);
        assert_eq!(Ipv4Config::Dhcp.validate(), Ok(Ipv4Config::Dhcp));

        let valid = Ipv4Config::Static {
            addr: Ipv4Addr::new(10, 0, 0, 2),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(10, 0, 0, 1)),
            dns: Some(Ipv4Addr::new(1, 1, 1, 1)),
        };
        assert_eq!(valid.validate(), Ok(valid));

        let bad_prefix = Ipv4Config::Static {
            addr: Ipv4Addr::new(10, 0, 0, 2),
            prefix_len: 33,
            gateway: None,
            dns: None,
        };
        assert_eq!(bad_prefix.validate(), Err(Status::INVALID_ARGUMENT));

        let bad_addr = Ipv4Config::Static {
            addr: Ipv4Addr::UNSPECIFIED,
            prefix_len: 24,
            gateway: None,
            dns: None,
        };
        assert_eq!(bad_addr.validate(), Err(Status::INVALID_ARGUMENT));
    }

    #[test]
    fn counters_accumulate_and_saturate() {
        let mut c = NetLinkCounters::zero();
        c.record_tx(1500);
        c.record_tx(64);
        c.record_rx(512);
        c.record_tx_error();
        c.record_rx_error();
        c.record_rx_error();

        assert_eq!(c.tx_bytes, 1564);
        assert_eq!(c.tx_frames, 2);
        assert_eq!(c.rx_bytes, 512);
        assert_eq!(c.rx_frames, 1);
        assert_eq!(c.tx_errors, 1);
        assert_eq!(c.rx_errors, 2);
        assert_eq!(c.total_errors(), 3);

        c.tx_bytes = u64::MAX - 10;
        c.rx_bytes = u64::MAX - 5;
        c.tx_frames = u32::MAX;
        c.rx_frames = u32::MAX;
        c.tx_errors = u32::MAX - 1;
        c.rx_errors = 10;

        c.record_tx(100);
        c.record_rx(100);
        c.record_tx_error();
        c.record_tx_error();
        c.record_rx_error();

        assert_eq!(c.tx_bytes, u64::MAX);
        assert_eq!(c.rx_bytes, u64::MAX);
        assert_eq!(c.tx_frames, u32::MAX);
        assert_eq!(c.rx_frames, u32::MAX);
        assert_eq!(c.tx_errors, u32::MAX);
        assert_eq!(c.rx_errors, 11);
        assert_eq!(c.total_errors(), u32::MAX);
    }

    #[test]
    fn snapshot_syncs_health_and_metrics_to_registry() {
        let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )
        .unwrap();

        let mut snap = NetLinkSnapshot::new("eth0", LinkTransport::EthernetRmii);
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Offline);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(0));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(0));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(0));

        snap.state = LinkState::Negotiating;
        snap.counters.tx_errors = 2;
        snap.counters.rx_errors = 3;
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Degraded);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(0));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(5));

        snap.state = LinkState::Up;
        snap.speed_mbps = 100;
        snap.full_duplex = true;
        snap.counters.tx_errors = u32::MAX;
        snap.counters.rx_errors = 42;
        snap.sync_to_registry(&mut reg).unwrap();
        let entry = reg.get("eth0").unwrap();
        assert_eq!(entry.health(), DeviceHealth::Healthy);
        assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
        assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
        assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
        assert_eq!(entry.metric(MetricKey::ErrorCount), Some(i32::MAX));

        let missing = NetLinkSnapshot::new("eth9", LinkTransport::UsbCdcNcm);
        assert_eq!(missing.sync_to_registry(&mut reg), Err(Status::NOT_FOUND));
    }

    #[test]
    fn net_link_and_blanket_mut_ref_work() {
        let mut dev = DummyLink::new();
        {
            let mut link: &mut dyn NetLink = &mut dev;
            let snap = link.link_snapshot().unwrap();
            assert_eq!(snap.id, "eth0");
            assert_eq!(snap.state, LinkState::Up);

            let cfg = Ipv4Config::Static {
                addr: Ipv4Addr::new(192, 168, 10, 5),
                prefix_len: 24,
                gateway: Some(Ipv4Addr::new(192, 168, 10, 1)),
                dns: None,
            };
            link.set_ipv4_config(cfg).unwrap();

            // Exercise blanket `impl<L: NetLink + ?Sized> NetLink for &mut L`.
            let nested = &mut link;
            let updated = nested.link_snapshot().unwrap();
            assert_eq!(updated.ipv4, Some(Ipv4Addr::new(192, 168, 10, 5)));
            assert_eq!(updated.prefix_len, 24);
            assert_eq!(updated.gateway, Some(Ipv4Addr::new(192, 168, 10, 1)));
            assert_eq!(
                nested.set_ipv4_config(Ipv4Config::Static {
                    addr: Ipv4Addr::UNSPECIFIED,
                    prefix_len: 24,
                    gateway: None,
                    dns: None,
                }),
                Err(Status::INVALID_ARGUMENT)
            );
        }
        assert_eq!(dev.snapshot.ipv4, Some(Ipv4Addr::new(192, 168, 10, 5)));
    }

    #[cfg(feature = "async")]
    #[test]
    fn async_net_link_and_blanket_mut_ref_work() {
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        fn block_on<F: Future>(fut: F) -> F::Output {
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            let mut fut = pin!(fut);
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => val,
                Poll::Pending => panic!("sync test future returned Pending"),
            }
        }

        async fn drive<L: AsyncNetLink>(mut link: L) {
            let initial = link.link_snapshot_async().await.unwrap();
            assert_eq!(initial.id, "eth0");
            assert_eq!(initial.config, Ipv4Config::Dhcp);

            let cfg = Ipv4Config::Static {
                addr: Ipv4Addr::new(10, 20, 30, 40),
                prefix_len: 16,
                gateway: Some(Ipv4Addr::new(10, 20, 0, 1)),
                dns: Some(Ipv4Addr::new(10, 20, 0, 2)),
            };
            link.set_ipv4_config_async(cfg).await.unwrap();
            let updated = link.link_snapshot_async().await.unwrap();
            assert_eq!(updated.ipv4, Some(Ipv4Addr::new(10, 20, 30, 40)));
            assert_eq!(updated.prefix_len, 16);
            assert_eq!(updated.gateway, Some(Ipv4Addr::new(10, 20, 0, 1)));

            assert_eq!(
                link.set_ipv4_config_async(Ipv4Config::Static {
                    addr: Ipv4Addr::new(10, 20, 30, 40),
                    prefix_len: 33,
                    gateway: None,
                    dns: None,
                })
                .await,
                Err(Status::INVALID_ARGUMENT)
            );
        }

        let mut dev = DummyLink::new();
        block_on(drive(&mut dev));
        assert_eq!(dev.snapshot.ipv4, Some(Ipv4Addr::new(10, 20, 30, 40)));
        assert_eq!(dev.snapshot.prefix_len, 16);
    }
}
