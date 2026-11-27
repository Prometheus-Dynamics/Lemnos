#![cfg(feature = "async")]

use lemnos_driver_gt911::{ADDR_SECONDARY, Controller, Gt911, Status, TouchPoint, reg};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_gt9271(addr: u8) -> MockI2c {
    // Product "9271", FW 0x1040, X=800, Y=1280, Vendor=0x00
    let info: [u8; 11] = [
        b'9', b'2', b'7', b'1', 0x40, 0x10, 0x20, 0x03, 0x00, 0x05, 0x00,
    ];
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits16)
        .with_registers(addr, reg::PRODUCT_ID, &info)
        .with_registers(addr, reg::STATUS, &[0x81])
        .with_registers(
            addr,
            reg::POINT_1,
            &[0x02, 0x90, 0x01, 0x80, 0x02, 0x20, 0x00, 0x00],
        )
        .with_pending_polls(1)
}

#[test]
fn async_probe_info_and_poll_match_sync_behavior() {
    let bus = mock_gt9271(ADDR_SECONDARY);
    block_on(async {
        let mut touch = Gt911::probe_async(bus.clone()).await.unwrap();
        assert_eq!(touch.address(), ADDR_SECONDARY);
        assert_eq!(touch.controller(), Some(Controller::Gt9271));
        assert_eq!(touch.max_points(), 10);

        let info = touch.read_info_async().await.unwrap();
        assert_eq!(info.product_id_str(), Some("9271"));
        assert_eq!(touch.read_resolution_async().await.unwrap(), (800, 1280));

        let report = touch.poll_async().await.unwrap().unwrap();
        assert_eq!(
            report.points(),
            &[TouchPoint {
                id: 2,
                x: 400,
                y: 640,
                size: 32,
            }]
        );
        // STATUS cleared back to 0x00, so next poll returns None.
        assert_eq!(bus.register(ADDR_SECONDARY, reg::STATUS), 0x00);
        assert_eq!(touch.poll_async().await.unwrap(), None);

        bus.fail_next(ErrorKind::Nack);
        assert_eq!(touch.poll_async().await, Err(Status::IO));
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(touch.poll_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_poll_allocates_nothing() {
    let bus = mock_gt9271(ADDR_SECONDARY);
    let mut touch = block_on(Gt911::probe_async(bus.clone())).unwrap();
    // Warm up STATUS write so MockI2c's BTreeMap node already exists before counting.
    let _ = block_on(touch.poll_async()).unwrap();
    let _ = bus
        .clone()
        .with_registers(ADDR_SECONDARY, reg::STATUS, &[0x81]);
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let report = touch.poll_async().await.unwrap().unwrap();
            assert_eq!(report.count, 1);
            assert!(touch.poll_async().await.unwrap().is_none());
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_touch_controller_trait_polls_gt9271_without_alloc() {
    use lemnos_driver_gt911::AsyncTouchController;

    async fn poll_generic_async<T: AsyncTouchController>(dev: &mut T) -> (usize, usize) {
        let report = dev.poll_touch_async().await.unwrap().unwrap();
        (dev.max_points(), report.len())
    }

    let bus = mock_gt9271(ADDR_SECONDARY);
    let mut touch = block_on(Gt911::probe_async(bus.clone())).unwrap();
    let _ = block_on(poll_generic_async(&mut touch));
    let _ = bus
        .clone()
        .with_registers(ADDR_SECONDARY, reg::STATUS, &[0x81]);
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(poll_generic_async(&mut touch)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (10, 1));
}
