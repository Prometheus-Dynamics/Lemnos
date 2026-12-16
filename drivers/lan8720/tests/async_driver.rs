#![cfg(feature = "async")]

use lemnos_driver_lan8720::{
    DEFAULT_ADDRESS, Duplex, Lan8720, LinkMode, LinkSpeed, LinkState, LinkTransport,
    PHY_ID_LAN8720, PHY_ID1, PHY_ID2_LAN8720, Status, advertise, bmcr, bmsr, mcsr, pscsr, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockMdioBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_lan8720(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(
            addr,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_LAN8720 | 1)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::LPA, advertise::CSMA | advertise::FULL_100)
        .with_register(addr, reg::MCSR, mcsr::EDPWRDOWN)
        .with_register(addr, reg::PSCSR, pscsr::AUTODONE | pscsr::SPEED_100M_FULL)
        .with_register(addr, reg::SECR, 3)
        .with_pending_polls(1)
}

#[test]
fn async_scan_init_pscsr_and_snapshot_match_sync() {
    let bus = mock_lan8720(DEFAULT_ADDRESS);
    bus.queue_reads(DEFAULT_ADDRESS, reg::BMCR, &[bmcr::RESET, bmcr::ANENABLE]);
    let mut delay = MockDelay::new();

    block_on(async {
        let mut phy = Lan8720::scan_async(bus.clone()).await.unwrap();
        assert_eq!(phy.address(), DEFAULT_ADDRESS);
        assert_eq!(
            phy.init_async(&mut delay).await.unwrap().raw(),
            PHY_ID_LAN8720 | 1
        );
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, reg::MCSR) & mcsr::EDPWRDOWN,
            0
        );

        assert_eq!(phy.is_link_up_async().await, Ok(true));
        assert_eq!(phy.read_symbol_errors_async().await, Ok(3));
        let sp = phy.read_special_status_async().await.unwrap();
        assert!(sp.autodone);
        assert_eq!(
            sp.mode,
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
    let bus = mock_lan8720(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut phy = Lan8720::new(bus, DEFAULT_ADDRESS).unwrap();

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert_eq!(phy.is_link_up_async().await, Ok(true));
            let sp = phy.read_special_status_async().await.unwrap();
            assert!(sp.autodone);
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
        assert_eq!(phy.read_id_async().await.unwrap().raw(), PHY_ID_LAN8720 | 1);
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

    let bus = mock_lan8720(DEFAULT_ADDRESS);
    let mut phy = Lan8720::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(check(&mut phy));
    assert_ne!(bus.register(DEFAULT_ADDRESS, reg::BMCR) & bmcr::PDOWN, 0);
}
