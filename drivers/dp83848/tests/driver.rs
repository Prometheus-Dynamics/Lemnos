use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_dp83848::{
    DEFAULT_ADDRESS, Dp83848, Dp83848PhyStatus, Duplex, LinkMode, LinkSpeed, LinkState, LinkStatus,
    LinkTransport, PHY_ID_DP83848, PHY_ID1, PHY_ID2_DP83848, RmiiConfig, RmiiRevision, Status,
    advertise, bmcr, bmsr, link_status_to_snapshot, physts, physts_to_snapshot, rbr, reg,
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

fn mock_dp83848(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_DP83848)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::PHYSTS, 0x0000)
        .with_register(addr, reg::RBR, 0x0001)
        .with_register(addr, reg::RXERCNT, 0)
}

#[test]
fn validates_address_probes_oui_and_scans_bus() {
    let bus = mock_dp83848(DEFAULT_ADDRESS);
    assert_eq!(
        Dp83848::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut phy = Dp83848::scan(bus.clone()).unwrap();
    assert_eq!(phy.address(), DEFAULT_ADDRESS);
    let id = phy.probe().unwrap();
    assert_eq!(id.raw(), PHY_ID_DP83848);
    assert_eq!(id.oui(), 0x08_0017);
    assert_eq!(id.model(), 0x09);
    assert_eq!(id.revision(), 0x00);
    assert!(id.is_dp83848());

    // Wrong OUI fails probe and init without writing any register.
    let bad_bus = MockMdioBus::new()
        .with_register(1, reg::PHYSID1, 0x0022)
        .with_register(1, reg::PHYSID2, 0x1560);
    assert_eq!(
        Dp83848::scan(bad_bus.clone()).unwrap_err(),
        Status::NO_DEVICE
    );
    let mut bad = Dp83848::new(bad_bus, 1).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(bad.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_rmii_programs_rbr_and_starts_autoneg() {
    let bus = mock_dp83848(DEFAULT_ADDRESS);
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMCR,
        &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE],
    );
    let mut phy = Dp83848::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let mut delay = MockDelay::new();

    // Reject invalid elastic_buf (> 3) before touching bus.
    let bad = RmiiConfig::rmii(RmiiRevision::Rev1_2).with_elastic_buf(4);
    assert_eq!(
        phy.init_rmii(bad, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(delay.total_ns, 0);

    let rmii = RmiiConfig::rmii(RmiiRevision::Rev1_0).with_elastic_buf(2);
    let id = phy.init_rmii(rmii, &mut delay).unwrap();
    assert_eq!(id.raw(), PHY_ID_DP83848);
    assert_eq!(delay.total_ns, 15_000_000);
    let raw_rbr = bus.register(DEFAULT_ADDRESS, reg::RBR);
    assert_ne!(raw_rbr & rbr::RMII_MODE, 0);
    assert_ne!(raw_rbr & rbr::RMII_REV1_0, 0);
    assert_eq!(raw_rbr & rbr::ELAST_BUF_MASK, 2);
    assert_eq!(phy.read_rmii_config(), Ok(rmii));
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ADVERTISE),
        advertise::CSMA | advertise::ALL_10_100
    );
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::BMCR) & (bmcr::ANENABLE | bmcr::ANRESTART),
        0
    );

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_dp83848(DEFAULT_ADDRESS);
    let mut stuck = Dp83848::new(stuck_bus, DEFAULT_ADDRESS).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn physts_decode_link_status_snapshot_and_registry_sync() {
    // Verify DP83848 PHYSTS polarity: SPEED_10M = 1 => 10 Mbps, SPEED_10M = 0 => 100 Mbps!
    let s100f =
        Dp83848PhyStatus::decode(physts::LINK_UP | physts::DUPLEX_FULL | physts::ANEG_COMPLETE);
    assert!(s100f.link_up && s100f.autoneg_complete && !s100f.loopback);
    assert_eq!(
        s100f.mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full,
        })
    );
    let s10h = Dp83848PhyStatus::decode(physts::LINK_UP | physts::SPEED_10M);
    assert_eq!(
        s10h.mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    );
    let s10f = Dp83848PhyStatus::decode(physts::LINK_UP | physts::SPEED_10M | physts::DUPLEX_FULL);
    assert_eq!(
        s10f.mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    );
    let s100h = Dp83848PhyStatus::decode(physts::LINK_UP);
    assert_eq!(
        s100h.mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(Dp83848PhyStatus::decode(0).mode, None);

    let mac = Some([0x02, 0x55, 0x66, 0x77, 0x88, 0x99]);
    let bus = mock_dp83848(DEFAULT_ADDRESS);
    let mut phy = Dp83848::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    assert_eq!(phy.is_link_up(), Ok(false));

    // Latched-low first BMSR read followed by live link-up -> PHYSTS 100M Full.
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
        reg::PHYSTS,
        physts::LINK_UP | physts::DUPLEX_FULL | physts::ANEG_COMPLETE,
    );
    bus.set_register(DEFAULT_ADDRESS, reg::RXERCNT, 9);
    assert_eq!(phy.read_rxer_counter(), Ok(9));

    let snap = phy.to_net_link_snapshot("eth0", mac).unwrap();
    assert_eq!(snap.id, "eth0");
    assert_eq!(snap.transport, LinkTransport::EthernetRmii);
    assert_eq!(snap.state, LinkState::Up);
    assert_eq!(snap.speed_mbps, 100);
    assert!(snap.full_duplex);
    assert_eq!(snap.mac, mac);

    let psnap = phy.physts_net_link_snapshot("eth0", mac).unwrap();
    assert_eq!(psnap, snap);

    let mut reg: McuDeviceRegistry<4> = McuDeviceRegistry::new();
    reg.register(DeviceDescriptor::new(
        "eth0",
        DeviceClass::NetworkPhy,
        "dp83848",
    ))
    .unwrap();
    snap.sync_to_registry(&mut reg).unwrap();
    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

    // Forced 10M Half resolves directly from BMCR.
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::BMSR,
        bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
    );
    phy.force_mode(LinkSpeed::Mbps10, Duplex::Half).unwrap();
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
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
    assert_eq!(
        physts_to_snapshot("eth0", Dp83848PhyStatus::decode(0), None).state,
        LinkState::Down
    );
}

#[test]
fn hard_reset_power_loopback_and_errors() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Dp83848::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let bus = mock_dp83848(DEFAULT_ADDRESS);
    let mut phy = Dp83848::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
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
        assert_eq!(id.raw(), PHY_ID_DP83848);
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

    let bus = mock_dp83848(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PHYSTS,
            physts::LINK_UP | physts::DUPLEX_FULL | physts::ANEG_COMPLETE,
        );
    let mut phy = Dp83848::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    check(&mut phy);
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn steady_state_polling_and_snapshot_allocate_nothing() {
    let bus = mock_dp83848(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PHYSTS,
            physts::LINK_UP | physts::DUPLEX_FULL | physts::ANEG_COMPLETE,
        );
    bus.set_logging(false);
    let mut phy = Dp83848::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        assert_eq!(phy.is_link_up(), Ok(true));
        let st = phy.read_physts().unwrap();
        assert!(st.link_up);
        assert_eq!(phy.read_rxer_counter(), Ok(0));
        let s1 = phy.to_net_link_snapshot("eth0", None).unwrap();
        let s2 = phy.physts_net_link_snapshot("eth0", None).unwrap();
        assert_eq!(s1.state, LinkState::Up);
        assert_eq!(s2.speed_mbps, 100);
    });
    assert_eq!(allocs, 0);
}
