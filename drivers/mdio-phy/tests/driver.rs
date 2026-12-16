use lemnos_contract_net_phy::EthernetPhy;
use lemnos_driver_mdio_phy::{
    Clause22Phy, Duplex, LinkMode, LinkSpeed, LinkStatus, PhyId, PhyMatch, Status, advertise, bmcr,
    bmsr, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::digital::{ErrorType as PinErrorType, OutputPin};
use lemnos_hal::mock::{MockDelay, MockMdioBus};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const LAN8720A_MATCH: PhyMatch = PhyMatch {
    id1: 0x0007,
    id2: 0xC0F0,
    id2_mask: 0xFFF0,
};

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

fn mock_phy(addr: u8, id1: u16, id2: u16) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(addr, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(addr, reg::PHYSID1, id1)
        .with_register(addr, reg::PHYSID2, id2)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
}

#[test]
fn validates_address_matches_rules_and_scans_bus() {
    assert!(PhyMatch::ANY_PRESENT.matches(PhyId {
        id1: 0x0007,
        id2: 0xC0F1,
    }));
    assert!(!PhyMatch::ANY_PRESENT.matches(PhyId {
        id1: 0x0000,
        id2: 0x0000,
    }));
    assert!(!PhyMatch::ANY_PRESENT.matches(PhyId {
        id1: 0xFFFF,
        id2: 0xFFFF,
    }));
    assert!(PhyMatch::IP101G.matches(PhyId {
        id1: 0x0243,
        id2: 0x0C54,
    }));
    assert!(PhyMatch::IP101G.matches(PhyId {
        id1: 0x0243,
        id2: 0x0C5F,
    }));
    assert!(!PhyMatch::IP101G.matches(PhyId {
        id1: 0x0007,
        id2: 0xC0F0,
    }));

    // Two different Clause 22 PHYs on the same MDIO bus (LAN8720A at 0, IP101GR at 5).
    let bus = mock_phy(0, 0x0007, 0xC0F1)
        .with_register(5, reg::BMCR, bmcr::ANENABLE)
        .with_register(5, reg::BMSR, bmsr::ANEGCAPABLE | bmsr::ERCAP)
        .with_register(5, reg::PHYSID1, 0x0243)
        .with_register(5, reg::PHYSID2, 0x0C54)
        .with_register(5, reg::ADVERTISE, advertise::CSMA | advertise::ALL_10_100);

    assert_eq!(
        Clause22Phy::new(bus.clone(), 32).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    // `None` and `Some(PhyMatch::ANY_PRESENT)` return the first present PHY (addr 0).
    let mut first = Clause22Phy::scan(bus.clone(), None).unwrap();
    assert_eq!(first.address(), 0);
    assert_eq!(
        first.probe(Some(LAN8720A_MATCH)).unwrap().raw(),
        0x0007_C0F1
    );
    assert_eq!(first.probe(Some(PhyMatch::IP101G)), Err(Status::NO_DEVICE));

    // Targeted scan skips addr 0 and finds IP101GR at addr 5.
    let mut ip101 = Clause22Phy::scan(bus.clone(), Some(PhyMatch::IP101G)).unwrap();
    assert_eq!(ip101.address(), 5);
    let id = ip101.probe(Some(PhyMatch::IP101G)).unwrap();
    assert_eq!(id.raw(), 0x0243_0C54);
    assert_eq!(id.oui(), 0x00_90C3);
    assert_eq!(id.model(), 0x05);
    assert_eq!(id.revision(), 0x04);

    // Empty / floating-high or floating-low bus fails scan and init without writing.
    let empty_bus = MockMdioBus::new()
        .with_register(0, reg::PHYSID1, 0x0000)
        .with_register(0, reg::PHYSID2, 0x0000);
    assert_eq!(
        Clause22Phy::scan(empty_bus.clone(), None).unwrap_err(),
        Status::NO_DEVICE
    );
    let mut absent = Clause22Phy::new(empty_bus, 0).unwrap();
    let mut delay = MockDelay::new();
    assert_eq!(absent.init(None, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
}

#[test]
fn init_runs_soft_reset_polling_and_autoneg() {
    let bus = mock_phy(1, 0x2000, 0x5C90);
    // Simulate BMCR.RESET staying high for 2 polls then clearing on the 3rd.
    bus.queue_reads(1, reg::BMCR, &[bmcr::RESET, bmcr::RESET, bmcr::ANENABLE]);
    let mut phy = Clause22Phy::new(bus.clone(), 1).unwrap();
    let mut delay = MockDelay::new();

    let id = phy.init(None, &mut delay).unwrap();
    assert_eq!(id.raw(), 0x2000_5C90);
    // 3 * 5 ms = 15 ms
    assert_eq!(delay.total_ns, 15_000_000);
    assert_eq!(
        bus.register(1, reg::ADVERTISE),
        advertise::CSMA | advertise::ALL_10_100
    );
    assert_ne!(
        bus.register(1, reg::BMCR) & (bmcr::ANENABLE | bmcr::ANRESTART),
        0
    );

    // Stuck BMCR.RESET times out cleanly after 100 polls (500 ms).
    let stuck_bus = mock_phy(1, 0x2000, 0x5C90);
    let mut stuck = Clause22Phy::new(stuck_bus, 1).unwrap();
    let mut timeout_delay = MockDelay::new();
    assert_eq!(stuck.soft_reset(&mut timeout_delay), Err(Status::TIMED_OUT));
    assert_eq!(timeout_delay.total_ns, 500_000_000);
}

#[test]
fn link_status_reads_bmsr_twice_and_resolves_autoneg_and_forced_modes() {
    let bus = mock_phy(1, 0x0007, 0xC0F0);
    let mut phy = Clause22Phy::new(bus.clone(), 1).unwrap();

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
        1,
        reg::BMSR,
        &[
            bmsr::ANEGCAPABLE,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        ],
    );
    bus.set_register(
        1,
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

    // Table 28B-3 priority checks: 100M Half > 10M Full > 10M Half.
    bus.set_register(
        1,
        reg::BMSR,
        bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
    );
    bus.set_register(
        1,
        reg::LPA,
        advertise::CSMA | advertise::HALF_100 | advertise::FULL_10 | advertise::HALF_10,
    );
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps100,
            duplex: Duplex::Half,
        })
    );

    bus.set_register(
        1,
        reg::LPA,
        advertise::CSMA | advertise::FULL_10 | advertise::HALF_10,
    );
    assert_eq!(
        phy.link_status().unwrap().mode,
        Some(LinkMode {
            speed: LinkSpeed::Mbps10,
            duplex: Duplex::Full,
        })
    );

    bus.set_register(1, reg::LPA, advertise::CSMA | advertise::HALF_10);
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

    // Clause 22 10/100 registers cannot force 1000BASE-T.
    let bmcr_before = bus.register(1, reg::BMCR);
    assert_eq!(
        phy.force_mode(LinkSpeed::Mbps1000, Duplex::Full),
        Err(Status::NOT_SUPPORTED)
    );
    assert_eq!(bus.register(1, reg::BMCR), bmcr_before);
}

#[test]
fn hard_reset_power_loopback_and_errors() {
    let mut rst = TestPin::default();
    let mut delay = MockDelay::new();
    Clause22Phy::<MockMdioBus>::hard_reset(&mut rst, &mut delay).unwrap();
    assert_eq!(rst.log, vec![false, true]);
    assert_eq!(delay.total_ns, 60_000_000);

    let mut failing_rst = TestPin {
        log: Vec::new(),
        fail: Some(ErrorKind::Failed),
    };
    assert_eq!(
        Clause22Phy::<MockMdioBus>::hard_reset(&mut failing_rst, &mut delay),
        Err(Status::IO)
    );

    let bus = mock_phy(1, 0x0243, 0x0C54);
    let mut phy = Clause22Phy::new(bus.clone(), 1).unwrap();
    phy.set_power_down(true).unwrap();
    assert_ne!(bus.register(1, reg::BMCR) & bmcr::PDOWN, 0);
    phy.set_power_down(false).unwrap();
    assert_eq!(bus.register(1, reg::BMCR) & bmcr::PDOWN, 0);

    phy.set_loopback(true).unwrap();
    assert_ne!(bus.register(1, reg::BMCR) & bmcr::LOOPBACK, 0);
    phy.set_loopback(false).unwrap();
    assert_eq!(bus.register(1, reg::BMCR) & bmcr::LOOPBACK, 0);

    assert_eq!(phy.read_reg(32), Err(Status::INVALID_ARGUMENT));
    assert_eq!(phy.write_reg(32, 0), Err(Status::INVALID_ARGUMENT));

    bus.fail_next(ErrorKind::Timeout);
    assert_eq!(phy.link_status(), Err(Status::TIMED_OUT));
}

#[test]
fn polymorphic_ethernet_phy_trait_works() {
    fn check_phy(phy: &mut dyn EthernetPhy) {
        assert_eq!(phy.read_id().unwrap().raw(), 0x0243_0C54);
        let status = phy.link_status().unwrap();
        assert!(status.up && status.autoneg_complete);
        assert_eq!(
            status.mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Full,
            })
        );
        assert_eq!(
            phy.force_mode(LinkSpeed::Mbps1000, Duplex::Full),
            Err(Status::NOT_SUPPORTED)
        );
        phy.force_mode(LinkSpeed::Mbps10, Duplex::Full).unwrap();
        assert_eq!(
            phy.link_status().unwrap().mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps10,
                duplex: Duplex::Full,
            })
        );
        phy.start_autoneg().unwrap();
        phy.set_power_down(true).unwrap();
    }

    let bus = mock_phy(1, 0x0243, 0x0C54)
        .with_register(
            1,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(1, reg::LPA, advertise::CSMA | advertise::FULL_100);
    let mut phy = Clause22Phy::new(bus.clone(), 1).unwrap();
    check_phy(&mut phy);
    assert_ne!(bus.register(1, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn steady_state_link_polling_allocates_nothing() {
    let bus = mock_phy(1, 0x0243, 0x0C54)
        .with_register(
            1,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(1, reg::LPA, advertise::CSMA | advertise::FULL_100);
    bus.set_logging(false);
    let mut phy = Clause22Phy::new(bus, 1).unwrap();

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
