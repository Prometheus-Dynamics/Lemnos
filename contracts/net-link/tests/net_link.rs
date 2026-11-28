use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_contract_net_link::{
    Ipv4Addr, Ipv4Config, LinkState, LinkTransport, NetLink, NetLinkSnapshot, Result, Status,
};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

struct MockLink {
    snapshot: NetLinkSnapshot,
}

impl MockLink {
    const fn new(id: &'static str, transport: LinkTransport) -> Self {
        Self {
            snapshot: NetLinkSnapshot::new(id, transport),
        }
    }
}

impl NetLink for MockLink {
    fn link_snapshot(&mut self) -> Result<NetLinkSnapshot> {
        Ok(self.snapshot)
    }

    fn set_ipv4_config(&mut self, config: Ipv4Config) -> Result<()> {
        let valid = config.validate()?;
        self.snapshot.config = valid;
        if let Ipv4Config::Static {
            addr,
            prefix_len,
            gateway,
            ..
        } = valid
        {
            self.snapshot.ipv4 = Some(addr);
            self.snapshot.prefix_len = prefix_len;
            self.snapshot.gateway = gateway;
        }
        Ok(())
    }
}

#[test]
fn steady_state_net_link_operations_allocate_nothing() {
    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    let mut link = MockLink::new("eth0", LinkTransport::EthernetRmii);

    let (res, allocs) = allocations(|| -> Result<()> {
        reg.register(
            DeviceDescriptor::new("eth0", DeviceClass::NetworkPhy, "ip101").with_bus_label("rmii0"),
        )?;

        let mask = Ipv4Addr::netmask_from_prefix(24)?;
        if mask != Ipv4Addr::new(255, 255, 255, 0) {
            return Err(Status::INVALID_ARGUMENT);
        }

        link.set_ipv4_config(Ipv4Config::Static {
            addr: Ipv4Addr::new(192, 168, 50, 10),
            prefix_len: 24,
            gateway: Some(Ipv4Addr::new(192, 168, 50, 1)),
            dns: Some(Ipv4Addr::new(192, 168, 50, 1)),
        })?;

        link.snapshot.state = LinkState::Negotiating;
        link.snapshot.sync_to_registry(&mut reg)?;

        link.snapshot.state = LinkState::Up;
        link.snapshot.mac = Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
        link.snapshot.speed_mbps = 100;
        link.snapshot.full_duplex = true;
        link.snapshot.counters.record_tx(1514);
        link.snapshot.counters.record_rx(64);
        link.snapshot.counters.record_tx_error();
        link.snapshot.counters.record_rx_error();

        let snap = link.link_snapshot()?;
        snap.sync_to_registry(&mut reg)?;
        Ok(())
    });

    res.unwrap();
    assert_eq!(
        allocs, 0,
        "net-link steady-state paths must allocate nothing"
    );

    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));
    assert_eq!(entry.metric(MetricKey::ErrorCount), Some(2));
}
