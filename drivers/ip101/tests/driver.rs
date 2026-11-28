use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_ip101::{
    DEFAULT_ADDRESS, DEFAULT_PAGE, Duplex, Ip101, Ip101Page16Status, LinkMode, LinkSpeed,
    LinkState, LinkStatus, LinkTransport, PHY_ID_IP101G, PHY_ID1, PHY_ID2_IP101G, Status,
    advertise, bmcr, bmsr, cssr, link_status_to_snapshot, page16_status_to_snapshot, reg,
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

fn mock_ip101(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_IP101G)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
}

#[test]
fn validates_address_probes_oui_and_scans_bus() {
    let bus = mock_ip101(DEFAULT_ADDRESS);
    assert_eq!(
        Ip101::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut phy = Ip101::scan(bus.clone()).unwrap();
    assert_eq!(phy.address(), DEFAULT_ADDRESS);
    let id = phy.probe().unwrap();
    assert_eq!(id.raw(), PHY_ID_IP101G);
    assert_eq!(id.oui(), 0x00_90C3);
    assert_eq!(id.model(), 0x05);
    assert_eq!(id.revision(), 0x04);
    assert!(id.is_ip101g());

    // Wrong OUI fails probe and init without writing any register.
    let bad_bus = MockMdioBus::new()
        .with_register(0, reg::PHYSID1, 0x0007)
        .with_register(0, reg::PHYSID2, 0xC0F0);
    assert_eq!(Ip101::scan(bad_bus.clone()).unwrap_err(), Status::NO_DEVICE);
    let mut bad = Ip101::new(bad_bus.clone(), 0).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(bad.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_runs_soft_reset_polling_page_select_and_autoneg() {
    let bus = mock_ip101(DEFAULT_ADDRESS);
    // Simulate BMCR.RESET staying high for 2 polls then clearing on the 3rd.
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMCR,
        &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE],
    );
    let mut phy = Ip101::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let mut delay = MockDelay::new();

    let id = phy.init(&mut delay).unwrap();
    assert_eq!(id.raw(), PHY_ID_IP101G);
    // 3 * 5 ms = 15 ms
    assert_eq!(delay.total_ns, 15_000_000);
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAGE_CTRL), DEFAULT_PAGE);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ADVERTISE),
        advertise::CSMA | advertise::ALL_10_100
    );
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::BMCR) & (bmcr::ANENABLE | bmcr::ANRESTART),
        0
    );

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_ip101(DEFAULT_ADDRESS);
    let mut stuck = Ip101::new(stuck_bus, DEFAULT_ADDRESS).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn link_status_reads_bmsr_twice_and_resolves_autoneg_and_forced_modes() {
    let bus = mock_ip101(DEFAULT_ADDRESS);
    let mut phy = Ip101::new(bus.clone(), DEFAULT_ADDRESS).unwrap();

    // Link initially down.
    assert_eq!(
        phy.link_status().unwrap(),
        LinkStatus {
            up: false,
            autoneg_complete: false,
            mode: None,
        }
    );

    // Latched-low first BMSR read followed by live link-up second read -> 100M Full.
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
        reg::LPA,
        advertise::CSMA | advertise::FULL_100 | advertise::HALF_100 | advertise::FULL_10,
    );
    assert_eq!(
        phy.link_status().unwrap(),
        LinkStatus {
            up: true,
            autoneg_complete: true,
            mode: Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Full,
            }),
        }
    );

    // Partner only supports 10M Half -> resolves to 10M Half.
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::BMSR,
        bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
    );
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

    // Forced 100M Half disables AN and resolves directly from BMCR.
    phy.force_mode(LinkSpeed::Mbps100, Duplex::Half).unwrap();
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );
}

#[test]
fn hard_reset_power_loopback_and_errors() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Ip101::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let bus = mock_ip101(DEFAULT_ADDRESS);
    let mut phy = Ip101::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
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
fn steady_state_link_polling_allocates_nothing() {
    let bus = mock_ip101(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::LPA,
            advertise::CSMA | advertise::FULL_100,
        );
    bus.set_logging(false);
    let mut phy = Ip101::new(bus, DEFAULT_ADDRESS).unwrap();

    let (_, allocs) = allocations(|| {
        let status = phy.link_status().unwrap();
        assert!(status.up);
        assert_eq!(
            status.mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Full,
            })
        );
    });
    assert_eq!(allocs, 0);
}

#[test]
fn polymorphic_ethernet_phy_contract_works() {
    use lemnos_contract_net_phy::{
        Duplex as PhyDuplex, EthernetPhy, LinkMode as PhyLinkMode, LinkSpeed as PhyLinkSpeed,
        LinkStatus as PhyLinkStatus,
    };

    fn check(phy: &mut dyn EthernetPhy) {
        let id = phy.read_id().unwrap();
        assert_eq!(id.raw(), PHY_ID_IP101G);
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

    let bus = mock_ip101(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::LPA,
            advertise::CSMA | advertise::FULL_100,
        );
    let mut phy = Ip101::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    check(&mut phy);
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn page16_cssr_status_and_net_link_snapshot_export() {
    let mac = Some([0x02, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
    let bus = mock_ip101(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::LPA,
            advertise::CSMA | advertise::FULL_100,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::CSSR,
            cssr::LINK_UP | cssr::FORCE_MDIX | cssr::OP_MODE_100M_FULL,
        );
    let mut phy = Ip101::new(bus.clone(), DEFAULT_ADDRESS).unwrap();

    assert_eq!(phy.is_link_up(), Ok(true));

    // Page 16 CSSR readback selects page 16 and decodes link_up, force_mdix, and 100M Full.
    let p16 = phy.read_page16_status().unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PAGE_CTRL), DEFAULT_PAGE);
    assert!(p16.link_up);
    assert!(p16.force_mdix);
    assert_eq!(
        p16.mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full,
        })
    );

    // Decode all 4 CSSR op_mode codes + unknown code.
    assert_eq!(
        Ip101Page16Status::decode(cssr::LINK_UP | cssr::OP_MODE_10M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Ip101Page16Status::decode(cssr::LINK_UP | cssr::OP_MODE_100M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Ip101Page16Status::decode(cssr::LINK_UP | cssr::OP_MODE_10M_FULL).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    );
    assert_eq!(Ip101Page16Status::decode(cssr::LINK_UP).mode, None);

    // Export NetLinkSnapshot from both Clause 22 and Page 16 CSSR and sync into McuDeviceRegistry.
    let snap = phy.to_net_link_snapshot("eth0", mac).unwrap();
    assert_eq!(snap.id, "eth0");
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, mac);

    let p16_snap = phy.page16_net_link_snapshot("eth0", mac).unwrap();
    assert_eq!(p16_snap, snap);

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(DeviceDescriptor::new(
        "eth0",
        DeviceClass::NetworkPhy,
        "ip101",
    ))
    .unwrap();
    snap.sync_to_registry(&mut reg).unwrap();
    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

    // Down & negotiating states map cleanly.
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

    let neg = page16_status_to_snapshot("eth0", Ip101Page16Status::decode(cssr::LINK_UP), None);
    assert_eq!(neg.state, LinkState::Negotiating);
}

#[test]
fn steady_state_page16_and_snapshot_allocate_nothing() {
    let bus = mock_ip101(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::LPA,
            advertise::CSMA | advertise::FULL_100,
        )
        .with_register(DEFAULT_ADDRESS, reg::PAGE_CTRL, DEFAULT_PAGE)
        .with_register(
            DEFAULT_ADDRESS,
            reg::CSSR,
            cssr::LINK_UP | cssr::OP_MODE_100M_FULL,
        );
    bus.set_logging(false);
    let mut phy = Ip101::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        assert_eq!(phy.is_link_up(), Ok(true));
        let p16 = phy.read_page16_status().unwrap();
        assert!(p16.link_up);
        let s1 = phy.to_net_link_snapshot("eth0", None).unwrap();
        let s2 = phy.page16_net_link_snapshot("eth0", None).unwrap();
        assert_eq!(s1.state, LinkState::Up);
        assert_eq!(s2.speed_mbps, 100);
    });
    assert_eq!(allocs, 0);
}
