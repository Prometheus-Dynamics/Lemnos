#![cfg(feature = "async")]

use lemnos_driver_ksz8081::{
    DEFAULT_ADDRESS, Duplex, Ksz8081, LinkMode, LinkSpeed, LinkState, LinkTransport,
    PHY_ID_KSZ8081, PHY_ID1, PHY_ID2_KSZ8081, RmiiRefClock, Status, advertise, bmcr, bmsr,
    phy_ctrl1, phy_ctrl2, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockMdioBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ksz8081(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(
            addr,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_KSZ8081 | 1)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::LPA, advertise::CSMA | advertise::FULL_100)
        .with_register(addr, reg::PHY_CTRL1, phy_ctrl1::OP_MODE_100M_FULL)
        .with_register(addr, reg::PHY_CTRL2, phy_ctrl2::HP_MDIX)
        .with_register(addr, reg::RXER_COUNTER, 2)
        .with_pending_polls(1)
}

#[test]
fn async_scan_init_clock_and_snapshot_match_sync() {
    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    bus.queue_reads(DEFAULT_ADDRESS, reg::BMCR, &[bmcr::RESET, bmcr::ANENABLE]);
    let mut delay = MockDelay::new();

    block_on(async {
        let mut phy = Ksz8081::scan_async(bus.clone()).await.unwrap();
        assert_eq!(phy.address(), DEFAULT_ADDRESS);
        assert_eq!(
            phy.init_with_clock_async(RmiiRefClock::Clock50Mhz, &mut delay)
                .await
                .unwrap()
                .raw(),
            PHY_ID_KSZ8081 | 1
        );
        assert_eq!(
            phy.read_rmii_ref_clock_async().await,
            Ok(RmiiRefClock::Clock50Mhz)
        );
        assert_eq!(phy.is_link_up_async().await, Ok(true));
        assert_eq!(phy.read_rxer_counter_async().await, Ok(2));

        let op = phy.read_op_mode_async().await.unwrap();
        assert_eq!(
            op.mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Full,
            })
        );

        let snap = phy
            .to_net_link_snapshot_async("eth0", Some([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]))
            .await
            .unwrap();
        assert_eq!(snap.transport, LinkTransport::EthernetRmii);
        assert_eq!(snap.state, LinkState::Up);
        assert_eq!(snap.speed_mbps, 100);
        assert!(snap.full_duplex);

        phy.force_mode_async(LinkSpeed::Mbps10, Duplex::Half)
            .await
            .unwrap();
        assert_eq!(
            phy.link_status_async().await.unwrap().mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps10,
                duplex: Duplex::Half,
            })
        );

        bus.fail_next(ErrorKind::Timeout);
        assert_eq!(phy.link_status_async().await, Err(Status::TIMED_OUT));
    });
    assert_eq!(delay.total_ns, 10_000_000);
}

#[test]
fn async_steady_state_link_poll_allocates_nothing() {
    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut phy = Ksz8081::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert_eq!(phy.is_link_up_async().await, Ok(true));
            let op = phy.read_op_mode_async().await.unwrap();
            assert!(op.mode.is_some());
            let snap = phy.to_net_link_snapshot_async("eth0", None).await.unwrap();
            assert_eq!(snap.state, LinkState::Up);
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn polymorphic_async_ethernet_phy_contract_works() {
    use lemnos_contract_net_phy::{
        AsyncEthernetPhy, Duplex as PhyDuplex, LinkMode as PhyLinkMode, LinkSpeed as PhyLinkSpeed,
    };

    async fn check<P: AsyncEthernetPhy>(mut phy: P) {
        assert_eq!(phy.read_id_async().await.unwrap().raw(), PHY_ID_KSZ8081 | 1);
        let status = phy.link_status_async().await.unwrap();
        assert!(status.up && status.autoneg_complete);
        assert_eq!(
            status.mode,
            Some(PhyLinkMode {
                speed: PhyLinkSpeed::Mbps100,
                duplex: PhyDuplex::Full,
            })
        );
        assert_eq!(
            phy.force_mode_async(PhyLinkSpeed::Mbps1000, PhyDuplex::Full)
                .await,
            Err(Status::NOT_SUPPORTED)
        );
        phy.force_mode_async(PhyLinkSpeed::Mbps100, PhyDuplex::Half)
            .await
            .unwrap();
        assert_eq!(
            phy.link_status_async().await.unwrap().mode,
            Some(PhyLinkMode {
                speed: PhyLinkSpeed::Mbps100,
                duplex: PhyDuplex::Half,
            })
        );
        phy.start_autoneg_async().await.unwrap();
        phy.set_power_down_async(true).await.unwrap();
    }

    let bus = mock_ksz8081(DEFAULT_ADDRESS);
    let mut phy = Ksz8081::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(check(&mut phy));
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}
