use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_ksz8081::{
    DEFAULT_ADDRESS, Duplex, Ksz8081, Ksz8081OpMode, LinkMode, LinkSpeed, LinkState, LinkStatus,
    LinkTransport, PHY_ID_KSZ8081, PHY_ID1, PHY_ID2_KSZ8081, RmiiRefClock, Status, advertise, bmcr,
    bmsr, link_status_to_snapshot, phy_ctrl1, phy_ctrl2, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{MockDelay, MockMdioBus};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Default)]
struct TestPin {
    log: Vec<bool>,
    fail: Option<ErrorKind>,
}

impl PinErrorType for TestPin {
    type Error = ErrorKind;
}

impl OutputPin for TestPin {
    fn set_low(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(false);
        Ok(())
    }

    fn set_high(&mut self) -> Result<(), ErrorKind> {
        if let Some(kind) = self.fail {
            return Err(kind);
        }
        self.log.push(true);
        Ok(())
    }
}

fn mock_ksz8081(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_KSZ8081 | 0x0001)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::PHY_CTRL1, phy_ctrl1::OP_MODE_AUTONEG)
        .with_register(addr, reg::PHY_CTRL2, phy_ctrl2::HP_MDIX)
        .with_register(addr, reg::RXER_COUNTER, 0)
}

#[test]
fn validates_address_probes_oui_and_scans_bus() {
    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    assert_eq!(
        Ksz8081::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut phy = Ksz8081::scan(bus.clone()).unwrap();
    assert_eq!(phy.address(), DEFAULT_ADDRESS);
    let id = phy.probe().unwrap();
    assert_eq!(id.raw(), PHY_ID_KSZ8081 | 1);
    assert_eq!(id.oui(), 0x00_0885);
    assert_eq!(id.model(), 0x16);
    assert_eq!(id.revision(), 0x01);
    assert!(id.is_ksz8081());

    // Wrong OUI fails probe and init without writing any register.
    let bad_bus = MockMdioBus::new()
        .with_register(0, reg::PHYSID1, 0x001C)
        .with_register(0, reg::PHYSID2, 0xC816);
    assert_eq!(
        Ksz8081::scan(bad_bus.clone()).unwrap_err(),
        Status::NO_DEVICE
    );
    let mut bad = Ksz8081::new(bad_bus, 0).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(bad.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_runs_soft_reset_polling_selects_rmii_clock_and_starts_autoneg() {
    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMCR,
        &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE],
    );
    let mut phy = Ksz8081::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let mut delay = MockDelay::new();

    let id = phy
        .init_with_clock(RmiiRefClock::Clock50Mhz, &mut delay)
        .unwrap();
    assert!(id.is_ksz8081());
    assert_eq!(delay.total_ns, 15_000_000);
    assert_eq!(phy.read_rmii_ref_clock(), Ok(RmiiRefClock::Clock50Mhz));
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::PHY_CTRL2) & phy_ctrl2::RMII_REF_CLK_50MHZ,
        0
    );
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::PHY_CTRL2) & phy_ctrl2::HP_MDIX,
        0
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ADVERTISE),
        advertise::CSMA | advertise::ALL_10_100
    );
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::BMCR) & (bmcr::ANENABLE | bmcr::ANRESTART),
        0
    );

    // Switch back to 25 MHz clock mode.
    phy.set_rmii_ref_clock(RmiiRefClock::Clock25Mhz).unwrap();
    assert_eq!(phy.read_rmii_ref_clock(), Ok(RmiiRefClock::Clock25Mhz));
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::PHY_CTRL2) & phy_ctrl2::RMII_REF_CLK_50MHZ,
        0
    );

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_ksz8081(DEFAULT_ADDRESS);
    let mut stuck = Ksz8081::new(stuck_bus, DEFAULT_ADDRESS).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn link_status_decodes_phy_ctrl1_and_falls_back_to_lpa() {
    assert_eq!(
        Ksz8081OpMode::decode(phy_ctrl1::OP_MODE_10M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Ksz8081OpMode::decode(phy_ctrl1::OP_MODE_100M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Ksz8081OpMode::decode(phy_ctrl1::OP_MODE_10M_FULL).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    );
    assert_eq!(
        Ksz8081OpMode::decode(phy_ctrl1::OP_MODE_100M_FULL).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full,
        })
    );
    assert_eq!(Ksz8081OpMode::decode(phy_ctrl1::OP_MODE_AUTONEG).mode, None);

    let mac = Some([0x02, 0x44, 0x55, 0x66, 0x77, 0x88]);
    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    let mut phy = Ksz8081::new(bus.clone(), DEFAULT_ADDRESS).unwrap();

    assert_eq!(phy.is_link_up(), Ok(false));

    // Latched-low first BMSR read followed by live link-up -> PHY_CTRL1 100M Full.
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMSR,
        &[
            bmsr::ANEGCAPABLE,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        ],
    );
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::PHY_CTRL1,
        phy_ctrl1::OP_MODE_100M_FULL,
    );
    bus.set_register(DEFAULT_ADDRESS, reg::RXER_COUNTER, 4);
    assert_eq!(phy.read_rxer_counter(), Ok(4));

    let snap = phy.to_net_link_snapshot("eth0", mac).unwrap();
    assert_eq!(snap.id, "eth0");
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, mac);

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(DeviceDescriptor::new(
        "eth0",
        DeviceClass::NetworkPhy,
        "ksz8081",
    ))
    .unwrap();
    snap.sync_to_registry(&mut reg).unwrap();
    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

    // PHY_CTRL1 = 000 falls back to IEEE 802.3 ADVERTISE & LPA -> 10M Half.
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::BMSR,
        bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
    );
    bus.set_register(DEFAULT_ADDRESS, reg::PHY_CTRL1, phy_ctrl1::OP_MODE_AUTONEG);
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::LPA,
        advertise::CSMA | advertise::HALF_10,
    );
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    );

    // Forced 100M Half resolves directly from BMCR.
    phy.force_mode(LinkSpeed::Mbps100, Duplex::Half).unwrap();
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );

    let down = link_status_to_snapshot(
        "eth0",
        LinkStatus {
            up: false,
            autoneg_complete: false,
            mode: None,
        },
        None,
    );
    assert_eq!(down.state, LinkState::Down);
    assert_eq!(down.speed_mbps, 0);
}

#[test]
fn hard_reset_power_loopback_and_errors() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Ksz8081::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    let mut phy = Ksz8081::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    phy.set_power_down(true).unwrap();
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
    phy.set_power_down(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);

    phy.set_loopback(true).unwrap();
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::LOOPBACK, 0);
    phy.set_loopback(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::LOOPBACK, 0);

    assert_eq!(phy.read_reg(32), Err(Status::INVALID_ARGUMENT));
    assert_eq!(phy.write_reg(32, 0), Err(Status::INVALID_ARGUMENT));

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(phy.link_status(), Err(Status::TIMED_OUT));
}

#[test]
fn polymorphic_ethernet_phy_contract_works() {
    use lemnos_contract_net_phy::{
        Duplex as PhyDuplex, EthernetPhy, LinkMode as PhyLinkMode, LinkSpeed as PhyLinkSpeed,
        LinkStatus as PhyLinkStatus,
    };

    fn check(phy: &mut dyn EthernetPhy) {
        let id = phy.read_id().unwrap();
        assert_eq!(id.raw(), PHY_ID_KSZ8081 | 1);
        assert_eq!(
            phy.link_status().unwrap(),
            PhyLinkStatus {
                up: true,
                autoneg_complete: true,
                mode: Some(PhyLinkMode {
                    speed: PhyLinkSpeed::Mbps100,
                    duplex: PhyDuplex::Full,
                }),
            }
        );
        assert_eq!(
            phy.force_mode(PhyLinkSpeed::Mbps1000, PhyDuplex::Full),
            Err(Status::NOT_SUPPORTED)
        );
        phy.force_mode(PhyLinkSpeed::Mbps10, PhyDuplex::Half)
            .unwrap();
        assert_eq!(
            phy.link_status().unwrap().mode,
            Some(PhyLinkMode {
                speed: PhyLinkSpeed::Mbps10,
                duplex: PhyDuplex::Half,
            })
        );
        phy.start_autoneg().unwrap();
        phy.set_power_down(true).unwrap();
    }

    let bus = mock_ksz8081(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PHY_CTRL1,
            phy_ctrl1::OP_MODE_100M_FULL,
        );
    let mut phy = Ksz8081::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    check(&mut phy);
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn steady_state_polling_and_snapshot_allocate_nothing() {
    let bus = mock_ksz8081(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PHY_CTRL1,
            phy_ctrl1::OP_MODE_100M_FULL,
        );
    bus.set_logging(false);
    let mut phy = Ksz8081::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        assert_eq!(phy.is_link_up(), Ok(true));
        let op = phy.read_op_mode().unwrap();
        assert!(op.mode.is_some());
        assert_eq!(phy.read_rxer_counter(), Ok(0));
        let snap = phy.to_net_link_snapshot("eth0", None).unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);
    });
    assert_eq!(allocs, 0);
}
