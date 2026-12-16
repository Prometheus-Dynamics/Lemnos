#![cfg(feature = "async")]

use lemnos_driver_cst816::{
    AsyncTouchController, CHIP_ID_CST816T, ChipVariant, Cst816, DEFAULT_ADDRESS, Gesture, Status,
    TouchEvent, TouchReport, TouchSample, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_cst816() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::GESTURE_ID),
            &[0x0B, 0x01, 0x80, 0x64, 0x00, 0xC8],
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CHIP_ID),
            &[CHIP_ID_CST816T, 0x01, 0x03],
        )
        .with_pending_polls(1)
}

#[test]
fn async_polymorphic_touch_controller_allocates_nothing() {
    async fn poll_generic_async<T: AsyncTouchController>(touch: &mut T) -> TouchReport {
        assert_eq!(touch.max_points(), 1);
        touch.poll_touch_async().await.unwrap().unwrap()
    }

    let bus = mock_cst816();
    let mut dev = Cst816::with_default_address(bus.clone());

    block_on(async {
        let info = dev.probe_async().await.unwrap();
        assert_eq!(info.variant, Some(ChipVariant::Cst816t));
        dev.set_auto_sleep_async(false).await.unwrap();
        dev.set_irq_control_async(0x41).await.unwrap();
        let frame = dev.read_frame_async().await.unwrap();
        assert_eq!(frame.gesture, Gesture::DoubleClick);
        let report = poll_generic_async(&mut dev).await;
        assert_eq!(
            report.points()[0],
            TouchSample {
                id: 0,
                event: TouchEvent::Contact,
                x: 100,
                y: 200,
                size: 0,
            }
        );

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_frame_async().await, Err(Status::BUSY));
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let r = poll_generic_async(&mut dev).await;
            assert_eq!(r.len(), 1);
        });
    });
    assert_eq!(allocs, 0, "async CST816 AsyncTouchController allocated");
}
