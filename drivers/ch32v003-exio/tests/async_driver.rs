#![cfg(feature = "async")]

use lemnos_driver_ch32v003_exio::{
    AsyncBacklightControl, Ch32v003Exio, DEFAULT_ADDRESS, PinDirection, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_exio() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_word_register(DEFAULT_ADDRESS, reg::INPUT, &[0b0101_1010])
        .with_word_register(DEFAULT_ADDRESS, reg::ADC, &[0xFF, 0x03])
        .with_pending_polls(1)
}

#[test]
fn async_gpio_backlight_and_adc_match_sync() {
    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());

    block_on(async {
        exio.init_async(0xFF, 0x07).await.unwrap();
        exio.set_pin_direction_async(7, PinDirection::Input)
            .await
            .unwrap();
        exio.set_low_async(0).await.unwrap();
        exio.set_high_async(3).await.unwrap();
        assert_eq!(exio.read_reg_async(reg::OUTPUT).await, Ok(0b0000_1110));
        assert_eq!(exio.read_pin_async(1).await, Ok(true));
        assert_eq!(exio.read_pin_async(0).await, Ok(false));
        assert_eq!(exio.read_adc_raw_async().await, Ok(1023));

        exio.set_brightness_percent_async(100).await.unwrap();
        assert_eq!(exio.read_reg_async(reg::PWM).await, Ok(255));

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(exio.set_brightness_async(0).await, Err(Status::BUSY));
    });
}

#[test]
fn generic_async_backlight_control_trait_allocates_nothing() {
    async fn dim_generic_async<B: AsyncBacklightControl>(bl: &mut B) {
        assert_eq!(bl.max_brightness(), 255);
        bl.set_brightness_async(64).await.unwrap();
        bl.set_brightness_async(255).await.unwrap();
    }

    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());
    block_on(async {
        exio.init_async(0xFF, 0xF7).await.unwrap();
        dim_generic_async(&mut exio).await;
    });
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            dim_generic_async(&mut exio).await;
            exio.set_low_async(1).await.unwrap();
            exio.set_high_async(1).await.unwrap();
            assert_eq!(exio.read_adc_raw_async().await, Ok(1023));
        })
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_io_expander_trait_drives_ch32v003_without_alloc() {
    use lemnos_driver_ch32v003_exio::AsyncIoExpander;

    async fn drive_generic_async<E: AsyncIoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), 8);
        exp.set_port_direction_async(0x0F).await.unwrap();
        exp.set_pin_direction_async(4, PinDirection::Output)
            .await
            .unwrap();
        exp.write_port_async(0x05).await.unwrap();
        exp.write_pin_async(4, true).await.unwrap();
        assert_eq!(exp.read_pin_async(1).await, Ok(true));
        exp.read_port_async().await.unwrap()
    }

    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());
    assert_eq!(block_on(drive_generic_async(&mut exio)), 0b0101_1010);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| block_on(drive_generic_async(&mut exio)));
    assert_eq!(allocs, 0);
    assert_eq!(port, 0b0101_1010);
}
