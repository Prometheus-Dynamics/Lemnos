#![cfg(feature = "async")]

use lemnos_driver_ft5x06::{
    ChipFamily, DEFAULT_ADDRESS, Ft5x06, InterruptMode, Status, TouchEvent, VENDOR_ID_FOCALTECH,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_ft5x06(chip_id: u8) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(
            DEFAULT_ADDRESS,
            reg::LIB_VERSION_H as u16,
            &[
                0x30,
                0x02,
                chip_id,
                0x00,
                0x00,
                0x09,
                0x00,
                VENDOR_ID_FOCALTECH,
            ],
        )
        .with_pending_polls(1)
}

#[test]
fn async_probe_poll_and_config_match_sync() {
    let bus = mock_ft5x06(0x55);
    let mut frame = [0u8; 2 + 5 * 6];
    frame[0] = 0x01;
    frame[1] = 2;
    // Point 0: Down, id=0, x=240, y=320, weight=50, area=4
    frame[2..8].copy_from_slice(&[0x00, 240, 0x01, 64, 50, 0x40]);
    // Point 1: Up, id=1, x=480, y=640, weight=0, area=1
    frame[8..14].copy_from_slice(&[0x41, 224, 0x12, 128, 0, 0x10]);
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(async {
        let info = touch.probe_async().await.unwrap();
        assert_eq!(info.family(), ChipFamily::Ft5x06);
        assert_eq!(info.firmware_version, 0x09);

        let report = touch.poll_async().await.unwrap();
        assert_eq!(report.gesture, 0x01);
        assert_eq!(report.count, 2);
        assert_eq!(report.points()[0].event, TouchEvent::Down);
        assert_eq!((report.points()[0].x, report.points()[0].y), (240, 320));
        assert_eq!(report.points()[1].event, TouchEvent::Up);
        assert_eq!((report.points()[1].x, report.points()[1].y), (480, 640));

        touch.set_threshold_async(18).await.unwrap();
        touch
            .set_interrupt_mode_async(InterruptMode::Polling)
            .await
            .unwrap();
        touch.set_active_period_async(10).await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(touch.poll_async().await, Err(Status::BUSY));
    });
}

#[test]
fn async_steady_state_polling_allocates_nothing() {
    let bus = mock_ft5x06(0x64);
    let mut frame = [0u8; 2 + 2 * 6];
    frame[1] = 1;
    frame[2..8].copy_from_slice(&[0x80, 120, 0x00, 80, 25, 0x20]);
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(async {
        touch.probe_async().await.unwrap();
        let _ = touch.poll_async().await.unwrap();
    });
    bus.set_logging(false);

    let (report, allocs) = allocations(|| block_on(touch.poll_async()).unwrap());
    assert_eq!(allocs, 0);
    assert_eq!(report.count, 1);
    assert_eq!(report.points()[0].event, TouchEvent::Contact);
}

#[test]
fn generic_async_touch_controller_trait_polls_ft6x36_without_alloc() {
    use lemnos_driver_ft5x06::AsyncTouchController;

    async fn poll_generic_async<T: AsyncTouchController>(dev: &mut T) -> (usize, usize, u16, u16) {
        let report = dev.poll_touch_async().await.unwrap().unwrap();
        let p = report.points()[0];
        (dev.max_points(), report.len(), p.x, p.y)
    }

    let bus = mock_ft5x06(0x64);
    let mut frame = [0u8; 2 + 2 * 6];
    frame[1] = 1;
    frame[2..8].copy_from_slice(&[0x80, 120, 0x00, 80, 25, 0x20]);
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, reg::GEST_ID as u16, &frame);

    let mut touch = Ft5x06::new(bus.clone(), DEFAULT_ADDRESS).unwrap();
    block_on(async {
        touch.probe_async().await.unwrap();
        let _ = poll_generic_async(&mut touch).await;
    });
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(poll_generic_async(&mut touch)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (2, 1, 120, 80));
}
