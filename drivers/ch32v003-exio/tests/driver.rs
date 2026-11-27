use lemnos_driver_ch32v003_exio::{
    BacklightControl, Ch32v003Exio, DEFAULT_ADDRESS, PinDirection, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_exio() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_word_register(DEFAULT_ADDRESS, reg::INPUT, &[0b1010_0101])
        // 10-bit ADC = 0x02AB (683) little-endian + upper unused bits set to verify masking.
        .with_word_register(DEFAULT_ADDRESS, reg::ADC, &[0xAB, 0xF2])
        .with_word_register(DEFAULT_ADDRESS, reg::RTC_INT, &[0x01])
}

#[test]
fn rejects_invalid_addresses_and_pin_indices() {
    let bus = mock_exio();
    assert_eq!(
        Ch32v003Exio::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Ch32v003Exio::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut exio = Ch32v003Exio::with_default_address(bus);
    assert_eq!(
        exio.set_pin_direction(8, PinDirection::Output),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(exio.set_high(8), Err(Status::INVALID_ARGUMENT));
    assert_eq!(exio.read_pin(8), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn drives_gpio_direction_output_input_pwm_and_adc() {
    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());

    exio.init(0x0F, 0x07).unwrap();
    assert_eq!(exio.direction_mask(), 0x0F);
    assert_eq!(exio.output_mask(), 0x07);
    assert_eq!(exio.read_reg(reg::MODE), Ok(0x0F));
    assert_eq!(exio.read_reg(reg::OUTPUT), Ok(0x07));

    // Individual pin direction and output toggles preserve other bits.
    exio.set_pin_direction(4, PinDirection::Output).unwrap();
    exio.set_pin_direction(0, PinDirection::Input).unwrap();
    assert_eq!(exio.read_reg(reg::MODE), Ok(0b0001_1110));

    exio.set_low(1).unwrap();
    exio.set_high(4).unwrap();
    assert_eq!(exio.read_reg(reg::OUTPUT), Ok(0b0001_0101));

    // Input readback, ADC 10-bit decode, RTC_INT read.
    assert_eq!(exio.read_input_mask(), Ok(0b1010_0101));
    assert_eq!(exio.read_pin(0), Ok(true));
    assert_eq!(exio.read_pin(1), Ok(false));
    assert_eq!(exio.read_pin(7), Ok(true));
    assert_eq!(exio.read_adc_raw(), Ok(0x02AB));
    assert_eq!(exio.read_rtc_int(), Ok(0x01));

    // PWM backlight (normal and inverted).
    exio.set_brightness_percent(50).unwrap();
    assert_eq!(exio.brightness(), 128);
    assert_eq!(exio.read_reg(reg::PWM), Ok(128));

    let mut inv = Ch32v003Exio::with_default_address(bus.clone()).with_inverted_pwm(true);
    inv.set_brightness(200).unwrap();
    assert_eq!(inv.read_reg(reg::PWM), Ok(55));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(exio.set_high(2), Err(Status::BUSY));
}

#[test]
fn generic_backlight_control_trait_and_steady_state_allocate_nothing() {
    fn dim_generic<B: BacklightControl>(bl: &mut B) {
        assert_eq!(bl.max_brightness(), 255);
        bl.set_brightness(100).unwrap();
        bl.set_brightness(255).unwrap();
    }

    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());
    exio.init(0xFF, 0xF7).unwrap();
    dim_generic(&mut exio);
    let _ = exio.read_adc_raw().unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        dim_generic(&mut exio);
        exio.set_low(0).unwrap();
        exio.set_high(0).unwrap();
        assert_eq!(exio.read_pin(7), Ok(true));
        assert_eq!(exio.read_adc_raw(), Ok(0x02AB));
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_io_expander_trait_drives_ch32v003_without_alloc() {
    use lemnos_driver_ch32v003_exio::IoExpander;

    fn drive_generic<E: IoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), 8);
        exp.set_port_direction(0x0F).unwrap();
        exp.set_pin_direction(4, PinDirection::Output).unwrap();
        exp.write_port(0x05).unwrap();
        exp.write_pin(4, true).unwrap();
        assert_eq!(exp.read_pin(0), Ok(true));
        exp.read_port().unwrap()
    }

    let bus = mock_exio();
    let mut exio = Ch32v003Exio::with_default_address(bus.clone());
    assert_eq!(drive_generic(&mut exio), 0b1010_0101);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| drive_generic(&mut exio));
    assert_eq!(allocs, 0);
    assert_eq!(port, 0b1010_0101);
}
