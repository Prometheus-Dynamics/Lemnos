#![cfg(feature = "async")]

use lemnos_driver_tca9554::{
    ADDR_A_BASE, AsyncIoExpander, DEFAULT_ADDRESS, PinDirection, Status, Tca9554, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_tca9554(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(
            addr,
            u16::from(reg::INPUT_PORT),
            &[0b1010_0101, 0xFF, 0x00, 0xFF],
        )
        .with_pending_polls(1)
}

#[test]
fn async_init_sync_and_gpio_match_sync() {
    let bus = mock_tca9554(DEFAULT_ADDRESS);
    let mut dev = Tca9554::with_default_address(bus.clone());

    block_on(async {
        dev.init_async(0x0F, 0x03).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIGURATION)),
            0xF0
        );
        dev.set_high_async(2).await.unwrap();
        dev.set_low_async(0).await.unwrap();
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_PORT)),
            0x06
        );
        assert_eq!(dev.read_pin_async(0).await, Ok(true));
        assert_eq!(dev.read_pin_async(1).await, Ok(false));

        let mut attached = Tca9554::with_default_address(bus.clone());
        attached.sync_from_hardware_async().await.unwrap();
        assert_eq!(attached.output_latch(), 0x06);
        assert_eq!(attached.config_mask(), 0xF0);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_input_port_async().await, Err(Status::BUSY));
    });
}

#[test]
fn generic_async_io_expander_trait_allocates_nothing() {
    async fn drive_generic_async<E: AsyncIoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), 8);
        exp.set_port_direction_async(0x0F).await.unwrap();
        exp.set_pin_direction_async(4, PinDirection::Output)
            .await
            .unwrap();
        exp.write_port_async(0x05).await.unwrap();
        exp.write_pin_async(4, true).await.unwrap();
        assert_eq!(exp.read_pin_async(0).await, Ok(true));
        exp.read_port_async().await.unwrap()
    }

    let bus = mock_tca9554(ADDR_A_BASE);
    let mut dev = Tca9554::new(bus.clone(), ADDR_A_BASE).unwrap();
    assert_eq!(block_on(drive_generic_async(&mut dev)), 0b1010_0101);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| block_on(drive_generic_async(&mut dev)));
    assert_eq!(allocs, 0);
    assert_eq!(port, 0b1010_0101);
}
