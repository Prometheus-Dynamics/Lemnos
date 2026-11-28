#![cfg(feature = "async")]

use lemnos_driver_dp83848::{
    DEFAULT_ADDRESS, Dp83848, Duplex, LinkMode, LinkSpeed, LinkState, LinkTransport,
    PHY_ID_DP83848, PHY_ID1, PHY_ID2_DP83848, RmiiConfig, RmiiRevision, Status, advertise, bmcr,
    bmsr, physts, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockMdioBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_dp83848(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(
            addr,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_DP83848)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::LPA, advertise::CSMA | advertise::FULL_100)
        .with_register(
            addr,
            reg::PHYSTS,
            physts::LINK_UP | physts::DUPLEX_FULL | physts::ANEG_COMPLETE,
        )
        .with_register(addr, reg::RBR, 0x0001)
        .with_register(addr, reg::RXERCNT, 3)
        .with_pending_polls(1)
}

#[test]
fn async_scan_init_rbr_and_snapshot_match_sync() {
    let bus = mock_dp83848(DEFAULT_ADDRESS);
    bus.queue_reads(DEFAULT_ADDRESS, reg::BMCR, &[bmcr::RESET, bmcr::ANENABLE]);
    let mut delay = MockDelay::new();
    let rmii = RmiiConfig::rmii(RmiiRevision::Rev1_2).with_elastic_buf(3);

    block_on(async {
        let mut phy = Dp83848::scan_async(bus.clone()).await.unwrap();
        assert_eq!(phy.address(), DEFAULT_ADDRESS);
        assert_eq!(
            phy.init_rmii_async(rmii, &mut delay).await.unwrap().raw(),
            PHY_ID_DP83848
        );
        assert_eq!(phy.read_rmii_config_async().await, Ok(rmii));
        assert_eq!(phy.is_link_up_async().await, Ok(true));
        assert_eq!(phy.read_rxer_counter_async().await, Ok(3));

        let st = phy.read_physts_async().await.unwrap();
        assert!(st.link_up && st.autoneg_complete);
        assert_eq!(
            st.mode,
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
        let psnap = phy
            .physts_net_link_snapshot_async("eth0", Some([0x02, 0x01, 0x02, 0x03, 0x04, 0x05]))
            .await
            .unwrap();
        assert_eq!(psnap, snap);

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
    let bus = mock_dp83848(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut phy = Dp83848::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert_eq!(phy.is_link_up_async().await, Ok(true));
            let st = phy.read_physts_async().await.unwrap();
            assert!(st.link_up);
            let s1 = phy.to_net_link_snapshot_async("eth0", None).await.unwrap();
            let s2 = phy
                .physts_net_link_snapshot_async("eth0", None)
                .await
                .unwrap();
            assert_eq!(s1.state, LinkState::Up);
            assert_eq!(s2.speed_mbps, 100);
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
        assert_eq!(phy.read_id_async().await.unwrap().raw(), PHY_ID_DP83848);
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

    let bus = mock_dp83848(DEFAULT_ADDRESS);
    let mut phy = Dp83848::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(check(&mut phy));
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}
