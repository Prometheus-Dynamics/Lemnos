use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_rtl8201::{
    DEFAULT_ADDRESS, Duplex, LinkMode, LinkSpeed, LinkState, LinkStatus, LinkTransport,
    PAGE_DEFAULT, PHY_ID_RTL8201F, PHY_ID1, PHY_ID2_RTL8201F, RmiiClockDirection, RmiiConfig,
    Rtl8201, Status, advertise, bmcr, bmsr, link_status_to_snapshot, reg, rmsr,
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

fn mock_rtl8201(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_RTL8201F)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::RMSR, 0x0FF2)
        .with_register(addr, reg::PSR, PAGE_DEFAULT)
}

#[test]
fn validates_address_probes_oui_and_scans_bus() {
    let bus = mock_rtl8201(DEFAULT_ADDRESS);
    assert_eq!(
        Rtl8201::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut phy = Rtl8201::scan(bus.clone()).unwrap();
    assert_eq!(phy.address(), DEFAULT_ADDRESS);
    let id = phy.probe().unwrap();
    assert_eq!(id.raw(), PHY_ID_RTL8201F);
    assert_eq!(id.oui(), 0x00_0732);
    assert_eq!(id.model(), 0x01);
    assert_eq!(id.revision(), 0x06);
    assert!(id.is_rtl8201f());

    // Wrong OUI (LAN8720) fails probe and init without writing any register.
    let bad_bus = MockMdioBus::new()
        .with_register(0, reg::PHYSID1, 0x0007)
        .with_register(0, reg::PHYSID2, 0xC0F0);
    assert_eq!(
        Rtl8201::scan(bad_bus.clone()).unwrap_err(),
        Status::NO_DEVICE
    );
    let mut bad = Rtl8201::new(bad_bus, 0).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(bad.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_rmii_programs_page7_rmsr_and_restores_page0() {
    let bus = mock_rtl8201(DEFAULT_ADDRESS);
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMCR,
        &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE],
    );
    let mut phy = Rtl8201::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let mut delay = MockDelay::new();

    // Reject out-of-range 4-bit offsets before touching bus.
    let bad_cfg = RmiiConfig::rmii(RmiiClockDirection::ExternalInput).with_offsets(16, 0);
    assert_eq!(
        phy.init_rmii(bad_cfg, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(delay.total_ns, 0);

    let rmii = RmiiConfig::rmii(RmiiClockDirection::ExternalInput).with_offsets(0x0A, 0x05);
    let id = phy.init_rmii(rmii, &mut delay).unwrap();
    assert_eq!(id.raw(), PHY_ID_RTL8201F);
    assert_eq!(delay.total_ns, 15_000_000);
    // Page 0 MUST be restored after Page 7 RMSR configuration!
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PSR), PAGE_DEFAULT);
    let raw_rmsr = bus.register(DEFAULT_ADDRESS, reg::RMSR);
    assert_ne!(raw_rmsr & rmsr::RMII_MODE, 0);
    assert_ne!(raw_rmsr & rmsr::CLKDIR_INPUT, 0);
    assert_eq!(RmiiConfig::decode(raw_rmsr), rmii);
    assert_eq!(phy.read_rmii_config(), Ok(rmii));
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::PSR), PAGE_DEFAULT);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::ADVERTISE),
        advertise::CSMA | advertise::ALL_10_100
    );
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::BMCR) & (bmcr::ANENABLE | bmcr::ANRESTART),
        0
    );

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_rtl8201(DEFAULT_ADDRESS);
    let mut stuck = Rtl8201::new(stuck_bus, DEFAULT_ADDRESS).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn link_status_snapshot_and_registry_sync() {
    let mac = Some([0x02, 0x33, 0x44, 0x55, 0x66, 0x77]);
    let bus = mock_rtl8201(DEFAULT_ADDRESS);
    let mut phy = Rtl8201::new(bus.clone(), DEFAULT_ADDRESS).unwrap();

    assert_eq!(phy.is_link_up(), Ok(false));
    assert_eq!(
        phy.link_status().unwrap(),
        LinkStatus {
            up: false,
            autoneg_complete: false,
            mode: None,
        }
    );

    // Latched-low first BMSR read followed by live link-up -> 100M Full.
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
        advertise::CSMA | advertise::FULL_100 | advertise::HALF_10,
    );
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
        "rtl8201",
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
    assert_eq!(down.speed_mbps, 0);
}

#[test]
fn hard_reset_power_loopback_and_errors() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Rtl8201::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let bus = mock_rtl8201(DEFAULT_ADDRESS);
    let mut phy = Rtl8201::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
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
        assert_eq!(id.raw(), PHY_ID_RTL8201F);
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

    let bus = mock_rtl8201(DEFAULT_ADDRESS)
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
    let mut phy = Rtl8201::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    check(&mut phy);
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn steady_state_polling_rmii_and_snapshot_allocate_nothing() {
    let bus = mock_rtl8201(DEFAULT_ADDRESS)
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
    let mut phy = Rtl8201::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        assert_eq!(phy.is_link_up(), Ok(true));
        let cfg = phy.read_rmii_config().unwrap();
        assert!(phy.configure_rmii(cfg).is_ok());
        let snap = phy.to_net_link_snapshot("eth0", None).unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);
    });
    assert_eq!(allocs, 0);
}
