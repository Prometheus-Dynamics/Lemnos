use lemnos_driver_tca9554::{
    ADDR_A_BASE, DEFAULT_ADDRESS, IoExpander, PinDirection, Status, Tca9554, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::MockI2c;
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
            &[0b1100_0011, 0xFF, 0x00, 0xFF],
        )
}

#[test]
fn rejects_out_of_range_addresses_and_pins() {
    let bus = mock_tca9554(DEFAULT_ADDRESS);
    assert_eq!(
        Tca9554::new(bus.clone(), 0x1F).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tca9554::new(bus.clone(), 0x28).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tca9554::new(bus.clone(), 0x37).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Tca9554::new(bus.clone(), 0x40).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    // TCA9554A address 0x38 is accepted.
    assert!(Tca9554::new(bus.clone(), ADDR_A_BASE).is_ok());

    let mut dev = Tca9554::with_default_address(bus);
    assert_eq!(
        dev.set_pin_direction(8, PinDirection::Output),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_high(8), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.read_pin(8), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn initializes_inverts_direction_polarity_and_drives_pins() {
    let bus = mock_tca9554(DEFAULT_ADDRESS);
    let mut dev = Tca9554::with_default_address(bus.clone());

    // output_dir_mask = 0x0F (P0..P3 outputs, P4..P7 inputs) -> hardware CONFIG = 0xF0.
    dev.init(0x0F, 0x0A).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_PORT)),
        0x0A
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POLARITY_INVERSION)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIGURATION)),
        0xF0
    );
    assert_eq!(dev.config_mask(), 0xF0);
    assert_eq!(dev.output_latch(), 0x0A);

    // Pin toggles and direction updates.
    dev.set_high(0).unwrap();
    dev.set_low(1).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_PORT)),
        0x09
    );

    dev.set_pin_direction(4, PinDirection::Output).unwrap();
    dev.set_pin_direction(0, PinDirection::Input).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIGURATION)),
        0b1110_0001
    );

    dev.set_polarity_inversion(0x80).unwrap();
    assert_eq!(dev.polarity_mask(), 0x80);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::POLARITY_INVERSION)),
        0x80
    );

    // Input reads and warm sync_from_hardware.
    assert_eq!(dev.read_input_port(), Ok(0b1100_0011));
    assert_eq!(dev.read_pin(0), Ok(true));
    assert_eq!(dev.read_pin(2), Ok(false));
    assert_eq!(dev.read_pin(7), Ok(true));

    let mut attached = Tca9554::with_default_address(bus.clone());
    attached.sync_from_hardware().unwrap();
    assert_eq!(attached.output_latch(), 0x09);
    assert_eq!(attached.polarity_mask(), 0x80);
    assert_eq!(attached.config_mask(), 0b1110_0001);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_input_port(), Err(Status::BUSY));
}

#[test]
fn generic_io_expander_trait_and_steady_state_allocate_nothing() {
    fn drive_generic<E: IoExpander>(exp: &mut E) -> u16 {
        assert_eq!(exp.pin_count(), 8);
        exp.set_port_direction(0x0F).unwrap();
        exp.set_pin_direction(4, PinDirection::Output).unwrap();
        exp.write_port(0x05).unwrap();
        exp.write_pin(4, true).unwrap();
        assert_eq!(exp.read_pin(0), Ok(true));
        exp.read_port().unwrap()
    }

    let bus = mock_tca9554(ADDR_A_BASE);
    let mut dev = Tca9554::new(bus.clone(), ADDR_A_BASE).unwrap();
    assert_eq!(drive_generic(&mut dev), 0b1100_0011);
    assert_eq!(
        bus.register(ADDR_A_BASE, u16::from(reg::CONFIGURATION)),
        !0x1Fu8
    );
    assert_eq!(bus.register(ADDR_A_BASE, u16::from(reg::OUTPUT_PORT)), 0x15);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| drive_generic(&mut dev));
    assert_eq!(allocs, 0);
    assert_eq!(port, 0b1100_0011);
}
