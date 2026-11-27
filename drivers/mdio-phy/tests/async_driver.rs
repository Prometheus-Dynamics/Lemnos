#![cfg(feature = "async")]

use lemnos_contract_net_phy::AsyncEthernetPhy;
use lemnos_driver_mdio_phy::{
    Clause22Phy, Duplex, LinkMode, LinkSpeed, PhyMatch, Status, advertise, bmcr, bmsr, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockMdioBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_phy(addr: u8, id1: u16, id2: u16) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(
            addr,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(addr, reg::PHYSID1, id1)
        .with_register(addr, reg::PHYSID2, id2)
        .with_register(
            addr,
            reg::ADVERTISE,
            advertise::CSMA | advertise::ALL_10_100,
        )
        .with_register(addr, reg::LPA, advertise::CSMA | advertise::FULL_100)
        .with_pending_polls(1)
}

#[test]
fn async_scan_init_and_link_status_match_sync() {
    let bus = mock_phy(2, 0x0243, 0x0C54);
    bus.queue_reads(2, reg::BMCR, &[bmcr::RESET, bmcr::ANENABLE]);
    let mut delay = MockDelay::new();

    block_on(async {
        let mut phy = Clause22Phy::scan_async(bus.clone(), Some(PhyMatch::IP101G))
            .await
            .unwrap();
        assert_eq!(phy.address(), 2);
        assert_eq!(
            phy.init_async(Some(PhyMatch::IP101G), &mut delay)
                .await
                .unwrap()
                .raw(),
            0x0243_0C54
        );

        let status = phy.link_status_async().await.unwrap();
        assert!(status.up && status.autoneg_complete);
        assert_eq!(
            status.mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Full,
            })
        );

        assert_eq!(
            phy.force_mode_async(LinkSpeed::Mbps1000, Duplex::Full)
                .await,
            Err(Status::NOT_SUPPORTED)
        );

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
fn async_ethernet_phy_trait_works() {
    async fn drive<P: AsyncEthernetPhy>(mut phy: P) {
        assert_eq!(phy.read_id_async().await.unwrap().raw(), 0x0007_C0F0);
        assert!(phy.link_status_async().await.unwrap().up);
        assert_eq!(
            phy.force_mode_async(LinkSpeed::Mbps1000, Duplex::Full)
                .await,
            Err(Status::NOT_SUPPORTED)
        );
        phy.force_mode_async(LinkSpeed::Mbps100, Duplex::Half)
            .await
            .unwrap();
        assert_eq!(
            phy.link_status_async().await.unwrap().mode,
            Some(LinkMode {
                speed: LinkSpeed::Mbps100,
                duplex: Duplex::Half,
            })
        );
        phy.start_autoneg_async().await.unwrap();
        phy.set_power_down_async(true).await.unwrap();
    }

    let bus = mock_phy(1, 0x0007, 0xC0F0);
    let mut phy = Clause22Phy::new(bus.clone(), 1).unwrap();
    block_on(drive(&mut phy));
    assert_ne!(bus.register(1, reg::BMCR) & bmcr::PDOWN, 0);
}

#[test]
fn async_steady_state_link_poll_allocates_nothing() {
    let bus = mock_phy(1, 0x0243, 0x0C54);
    bus.set_logging(false);
    let mut phy = Clause22Phy::new(bus, 1).unwrap();

    let (_, allocs) = allocations(|| {
        block_on(async {
            let status = phy.link_status_async().await.unwrap();
            assert!(status.up);
        });
    });
    assert_eq!(allocs, 0);
}
