#![cfg(feature = "async")]

mod common;

use common::PcfMockI2c;
use lemnos_driver_pcf8574::{
    ALT_MAX_ADDRESS, AsyncIoExpander, DEFAULT_ADDRESS, PIN_COUNT, Pcf8574, PinDirection, Status,
    Variant,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::block_on;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn async_gpio_input_preservation_and_rollback_match_sync() {
    let bus = PcfMockI2c::new(DEFAULT_ADDRESS).with_pending_polls(1);
    let mut dev = Pcf8574::with_default_address(bus.clone());

    block_on(async {
        dev.init_async(0x0F, 0x00).await.unwrap();
        assert_eq!(dev.output_mask(), 0x0F);
        assert_eq!(dev.output_levels(), 0x00);
        assert_eq!(bus.latch(), 0xF0);

        // Writing 0x00 keeps input bits 4..=7 high on the wire.
        dev.write_port_async(0x00).await.unwrap();
        assert_eq!(bus.latch(), 0xF0);

        dev.write_pin_async(2, true).await.unwrap();
        assert_eq!(bus.latch(), 0xF4);

        dev.write_masked_async(0xFF, 0x09).await.unwrap();
        assert_eq!(dev.output_levels(), 0x09);
        assert_eq!(bus.latch(), 0xF9);

        // Switching low output pin 1 to input immediately releases bit 1 high.
        dev.set_pin_direction_async(1, PinDirection::Input)
            .await
            .unwrap();
        assert_eq!(dev.output_mask(), 0x0D);
        assert_eq!(bus.latch(), 0xFB);

        // External pull-down on input pin 6.
        bus.set_external_inputs(0b1011_1111);
        assert_eq!(dev.read_port_async().await, Ok(0xBB));
        assert_eq!(dev.read_masked_async(0xF0).await, Ok(0xB0));
        assert_eq!(dev.read_pin_async(6).await, Ok(false));
        assert_eq!(dev.read_pin_async(7).await, Ok(true));

        dev.set_port_direction_async(0x00).await.unwrap();
        assert_eq!(bus.latch(), 0xFF);

        dev.write_raw_async(0x5A).await.unwrap();
        assert_eq!(bus.latch(), 0x5A);
        assert_eq!(dev.output_levels(), 0x5A);

        // Out-of-range pins rejected without bus transfers.
        bus.clear_log();
        assert_eq!(
            dev.set_pin_direction_async(8, PinDirection::Output).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(
            dev.write_pin_async(8, true).await,
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(dev.read_pin_async(8).await, Err(Status::INVALID_ARGUMENT));
        assert_eq!(bus.write_count(), 0);
        assert_eq!(bus.read_count(), 0);

        // Bus error propagation and shadow rollback.
        dev.init_async(0x0F, 0x05).await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.init_async(0xFF, 0x00).await, Err(Status::BUSY));
        assert_eq!(dev.output_mask(), 0x0F);
        assert_eq!(dev.output_levels(), 0x05);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(
            dev.set_pin_direction_async(0, PinDirection::Input).await,
            Err(Status::BUSY)
        );
        assert_eq!(dev.output_mask(), 0x0F);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.set_port_direction_async(0xFF).await, Err(Status::BUSY));
        assert_eq!(dev.output_mask(), 0x0F);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_pin_async(1, true).await, Err(Status::BUSY));
        assert_eq!(dev.output_levels(), 0x05);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_port_async(0xAA).await, Err(Status::BUSY));
        assert_eq!(dev.output_levels(), 0x05);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_masked_async(0x0F, 0x0A).await, Err(Status::BUSY));
        assert_eq!(dev.output_levels(), 0x05);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.write_raw_async(0x00).await, Err(Status::BUSY));
        assert_eq!(dev.output_levels(), 0x05);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_port_async().await, Err(Status::BUSY));
    });
}

#[test]
fn generic_async_io_expander_trait_allocates_nothing() {
    async fn drive_generic_async<E: AsyncIoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), PIN_COUNT);
        exp.set_port_direction_async(0xFF0F).await.unwrap();
        exp.set_pin_direction_async(4, PinDirection::Output)
            .await
            .unwrap();
        exp.write_port_async(0xFF05).await.unwrap();
        exp.write_pin_async(4, true).await.unwrap();
        assert_eq!(exp.read_pin_async(0).await, Ok(true));
        assert_eq!(exp.read_pin_async(6).await, Ok(false));
        exp.read_port_async().await.unwrap()
    }

    let addr = ALT_MAX_ADDRESS;
    let bus = PcfMockI2c::new(addr).with_pending_polls(1);
    bus.set_external_inputs(0b1011_1111);
    let mut dev = Pcf8574::new(bus.clone(), addr).unwrap();
    assert_eq!(dev.variant(), Variant::Pcf8574A);

    // Warm up before counting allocations.
    assert_eq!(block_on(drive_generic_async(&mut dev)), 0xB5);
    block_on(dev.write_masked_async(0x0F, 0x0A)).unwrap();
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        block_on(async {
            let p = drive_generic_async(&mut dev).await;
            dev.write_masked_async(0x0F, 0x0A).await.unwrap();
            let _ = dev.read_masked_async(0xF0).await.unwrap();
            p
        })
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0xB5);
}
