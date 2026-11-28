use lemnos_contract_mcu_registry::{
    DeviceClass, DeviceDescriptor, DeviceHealth, McuDeviceRegistry, MetricKey,
};
use lemnos_driver_lan8720::{
    DEFAULT_ADDRESS, Duplex, Lan8720, Lan8720SpecialStatus, LinkMode, LinkSpeed, LinkState,
    LinkStatus, LinkTransport, PHY_ID_LAN8720, PHY_ID1, PHY_ID2_LAN8720, Status, advertise, bmcr,
    bmsr, link_status_to_snapshot, mcsr, pscsr, reg,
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

fn mock_lan8720(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_LAN8720 | 0x0001)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::MCSR, mcsr::EDPWRDOWN | mcsr::ENERGYON)
        .with_register(addr, reg::PSCSR, 0x0040)
}

#[test]
fn validates_address_probes_oui_and_scans_bus() {
    let bus = mock_lan8720(DEFAULT_ADDRESS);
    assert_eq!(
        Lan8720::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut phy = Lan8720::scan(bus.clone()).unwrap();
    assert_eq!(phy.address(), DEFAULT_ADDRESS);
    let id = phy.probe().unwrap();
    assert_eq!(id.raw(), PHY_ID_LAN8720 | 1);
    assert_eq!(id.oui(), 0x00_01F0);
    assert_eq!(id.model(), 0x0F);
    assert_eq!(id.revision(), 0x01);
    assert!(id.is_lan8720());

    // Wrong OUI (e.g. IP101) fails probe and init without writing any register.
    let bad_bus = MockMdioBus::new()
        .with_register(1, reg::PHYSID1, 0x0243)
        .with_register(1, reg::PHYSID2, 0x0C54);
    assert_eq!(
        Lan8720::scan(bad_bus.clone()).unwrap_err(),
        Status::NO_DEVICE
    );
    let mut bad = Lan8720::new(bad_bus, 1).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(bad.init(&mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_runs_soft_reset_polling_clears_edpwrdown_and_starts_autoneg() {
    let bus = mock_lan8720(DEFAULT_ADDRESS);
    bus.queue_reads(
        DEFAULT_ADDRESS,
        reg::BMCR,
        &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE],
    );
    let mut phy = Lan8720::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    let mut delay = MockDelay::new();

    let id = phy.init(&mut delay).unwrap();
    assert!(id.is_lan8720());
    assert_eq!(delay.total_ns, 15_000_000);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::MCSR) & mcsr::EDPWRDOWN,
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

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_lan8720(DEFAULT_ADDRESS);
    let mut stuck = Lan8720::new(stuck_bus, DEFAULT_ADDRESS).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn link_status_reads_bmsr_twice_decodes_pscsr_and_falls_back_to_lpa() {
    let bus = mock_lan8720(DEFAULT_ADDRESS);
    let mut phy = Lan8720::new(bus.clone(), DEFAULT_ADDRESS).unwrap();

    // Link initially down.
    assert_eq!(phy.is_link_up(), Ok(false));
    assert_eq!(
        phy.link_status().unwrap(),
        LinkStatus {
            up: false,
            autoneg_complete: false,
            mode: None,
        }
    );

    // Latched-low first BMSR read followed by live link-up second read -> PSCSR 100M Full.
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
        reg::PSCSR,
        pscsr::AUTODONE | pscsr::SPEED_100M_FULL,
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

    // When PSCSR has unrecognized speed bits, falls back to IEEE 802.3 ADVERTISE & LPA.
    bus.set_register(
        DEFAULT_ADDRESS,
        reg::BMSR,
        bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
    );
    bus.set_register(DEFAULT_ADDRESS, reg::PSCSR, pscsr::AUTODONE);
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
fn pscsr_decode_net_link_snapshot_and_registry_sync() {
    assert_eq!(
        Lan8720SpecialStatus::decode(pscsr::AUTODONE | pscsr::SPEED_10M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Lan8720SpecialStatus::decode(pscsr::AUTODONE | pscsr::SPEED_100M_HALF).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );
    assert_eq!(
        Lan8720SpecialStatus::decode(pscsr::AUTODONE | pscsr::SPEED_10M_FULL).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    );
    assert_eq!(
        Lan8720SpecialStatus::decode(pscsr::AUTODONE | pscsr::SPEED_100M_FULL).mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Full,
        })
    );
    assert_eq!(Lan8720SpecialStatus::decode(0).mode, None);

    let mac = Some([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]);
    let bus = mock_lan8720(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PSCSR,
            pscsr::AUTODONE | pscsr::SPEED_100M_FULL,
        )
        .with_register(DEFAULT_ADDRESS, reg::SECR, 7);
    let mut phy = Lan8720::new(bus, DEFAULT_ADDRESS).unwrap();
    assert_eq!(phy.read_symbol_errors(), Ok(7));
    assert_eq!(phy.is_link_up(), Ok(true));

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
        "lan8720",
    ))
    .unwrap();
    snap.sync_to_registry(&mut reg).unwrap();
    let entry = reg.get("eth0").unwrap();
    assert_eq!(entry.health(), DeviceHealth::Healthy);
    assert_eq!(entry.metric(MetricKey::LinkUp), Some(1));
    assert_eq!(entry.metric(MetricKey::LinkSpeedMbps), Some(100));
    assert_eq!(entry.metric(MetricKey::LinkFullDuplex), Some(1));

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
    Lan8720::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let bus = mock_lan8720(DEFAULT_ADDRESS);
    let mut phy = Lan8720::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    phy.set_power_down(true).unwrap();
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
    phy.set_power_down(false).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);

    phy.set_energy_detect_power_down(true).unwrap();
    assert_ne!(
        bus.register(DEFAULT_ADDRESS, reg::MCSR) & mcsr::EDPWRDOWN,
        0
    );
    phy.set_energy_detect_power_down(false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, reg::MCSR) & mcsr::EDPWRDOWN,
        0
    );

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
        assert_eq!(id.raw(), PHY_ID_LAN8720 | 1);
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

    let bus = mock_lan8720(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PSCSR,
            pscsr::AUTODONE | pscsr::SPEED_100M_FULL,
        );
    let mut phy = Lan8720::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    check(&mut phy);
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn steady_state_polling_and_snapshot_allocate_nothing() {
    let bus = mock_lan8720(DEFAULT_ADDRESS)
        .with_register(
            DEFAULT_ADDRESS,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(
            DEFAULT_ADDRESS,
            reg::PSCSR,
            pscsr::AUTODONE | pscsr::SPEED_100M_FULL,
        )
        .with_register(DEFAULT_ADDRESS, reg::SECR, 0);
    bus.set_logging(false);
    let mut phy = Lan8720::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        assert_eq!(phy.is_link_up(), Ok(true));
        let sp = phy.read_special_status().unwrap();
        assert!(sp.autodone);
        assert_eq!(phy.read_symbol_errors(), Ok(0));
        let snap = phy.to_net_link_snapshot("eth0", None).unwrap();
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);
    });
    assert_eq!(allocs, 0);
}
