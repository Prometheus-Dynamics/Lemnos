#![cfg(feature = "async")]

use lemnos_driver_ip101::{
    DEFAULT_ADDRESS, Duplex, Ip101, LinkMode, LinkSpeed, PHY_ID_IP101G, PHY_ID1, PHY_ID2_IP101G,
    Status, advertise, bmcr, bmsr, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockMdioBus, block_on};
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ip101(addr: u8) -> MockMdioBus {
    MockMdioBus::new()
        .with_register(addr, reg::BMCR, bmcr::ANENABLE)
        .with_register(
            addr,
            reg::BMSR,
            bmsr::ANEGCAPABLE | bmsr::ANEGCOMPLETE | bmsr::LSTATUS,
        )
        .with_register(addr, reg::PHYSID1, PHY_ID1)
        .with_register(addr, reg::PHYSID2, PHY_ID2_IP101G)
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
    let bus = mock_ip101(DEFAULT_ADDRESS);
    bus.queue_reads(DEFAULT_ADDRESS, reg::BMCR, &[bmcr::RESET, bmcr::ANENABLE]);
    let mut delay = MockDelay::new();

    block_on(async {
        let mut phy = Ip101::scan_async(bus.clone()).await.unwrap();
        assert_eq!(phy.address(), DEFAULT_ADDRESS);
        assert_eq!(
            phy.init_async(&mut delay).await.unwrap().raw(),
            PHY_ID_IP101G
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
    let bus = mock_ip101(DEFAULT_ADDRESS);
    bus.set_logging(false);
    let mut phy = Ip101::new(bus, DEFAULT_ADDRESS).unwrap();

    let (_, allocs) = allocations(|| {
        block_on(async {
            let status = phy.link_status_async().await.unwrap();
            assert!(status.up);
        });
    });
    assert_eq!(allocs, 0);
}
