mod common;

use common::PcfMockI2c;
use lemnos_driver_pcf8574::{
    ALT_BASE_ADDRESS, ALT_MAX_ADDRESS, BASE_ADDRESS, DEFAULT_ADDRESS, IoExpander, MAX_ADDRESS,
    PIN_COUNT, Pcf8574, PinDirection, Status, Variant, compute_wire_byte,
};
use lemnos_hal::ErrorKind;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn validates_addresses_variants_and_rejects_invalid_pins() {
    let bus = PcfMockI2c::new(DEFAULT_ADDRESS);

    for bad in [0x1F, 0x28, 0x37, 0x40] {
        assert_eq!(
            Pcf8574::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    for addr in BASE_ADDRESS..=MAX_ADDRESS {
        let dev = Pcf8574::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.variant(), Variant::Pcf8574);
        assert_eq!(dev.output_mask(), 0x00);
        assert_eq!(dev.output_levels(), 0xFF);
        assert_eq!(dev.wire_byte(), 0xFF);
    }

    for addr in ALT_BASE_ADDRESS..=ALT_MAX_ADDRESS {
        let dev = Pcf8574::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.variant(), Variant::Pcf8574A);
        assert_eq!(dev.output_mask(), 0x00);
        assert_eq!(dev.output_levels(), 0xFF);
        assert_eq!(dev.wire_byte(), 0xFF);
    }

    let dev_a = Pcf8574::with_address_a(bus.clone());
    assert_eq!(dev_a.address(), ALT_BASE_ADDRESS);
    assert_eq!(dev_a.variant(), Variant::Pcf8574A);
    let _returned_bus = dev_a.release();

    let mut dev = Pcf8574::with_default_address(bus.clone());
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert_eq!(dev.variant(), Variant::Pcf8574);
    assert_eq!(dev.bus().latch(), 0xFF);
    dev.bus_mut().set_external_inputs(0xFF);

    assert_eq!(
        dev.set_pin_direction(8, PinDirection::Output),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write_pin(8, false), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.read_pin(8), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write_pin(255, true), Err(Status::INVALID_ARGUMENT));
    assert_eq!(bus.write_count(), 0);
    assert_eq!(bus.read_count(), 0);
}

#[test]
fn preserves_input_bits_high_on_all_masked_writes() {
    let bus = PcfMockI2c::new(DEFAULT_ADDRESS);
    let mut dev = Pcf8574::with_default_address(bus.clone());

    // Pins 0..=3 outputs, pins 4..=7 inputs. Initial outputs all low (0x00).
    // Wire byte MUST keep input bits 4..=7 high (0xF0).
    dev.init(0x0F, 0x00).unwrap();
    assert_eq!(dev.output_mask(), 0x0F);
    assert_eq!(dev.output_levels(), 0x00);
    assert_eq!(dev.wire_byte(), 0xF0);
    assert_eq!(bus.latch(), 0xF0);
    assert_eq!(bus.writes(), vec![0xF0]);

    // Writing 0x00 to the whole port must NEVER clear input bits on the wire.
    dev.write_port(0x00).unwrap();
    assert_eq!(bus.latch(), 0xF0);
    assert_eq!(dev.wire_byte(), 0xF0);

    // Trying to drive input pin 6 low updates shadow but keeps bit 6 high on the wire.
    dev.write_pin(6, false).unwrap();
    assert_eq!(bus.latch(), 0xF0);

    // External circuitry pulls input pin 5 low (bit 5 = 0) while input pins 4, 6, 7 float high.
    // Outputs 0..=3 are driven low by latch (0xF0), so sampled port = 0xF0 & 0xDF = 0xD0.
    bus.set_external_inputs(0b1101_1111);
    assert_eq!(dev.read_port(), Ok(0xD0));
    assert_eq!(dev.read_pin(5), Ok(false));
    assert_eq!(dev.read_pin(4), Ok(true));
    assert_eq!(dev.read_pin(6), Ok(true));
    assert_eq!(dev.read_pin(7), Ok(true));
    assert_eq!(dev.read_pin(0), Ok(false));
}

#[test]
fn single_pin_masked_raw_and_direction_release_high() {
    let addr = 0x3A;
    let bus = PcfMockI2c::new(addr);
    let mut dev = Pcf8574::new(bus.clone(), addr).unwrap();
    assert_eq!(dev.variant(), Variant::Pcf8574A);

    // Configure P0..=P3 as outputs driven low, P4..=P7 as inputs.
    dev.init(0x0F, 0x05).unwrap();
    assert_eq!(bus.latch(), 0xF5);
    bus.clear_log();

    // Drive P0 low, P1 high -> output_levels becomes 0x06, wire becomes 0xF6.
    dev.write_pin(0, false).unwrap();
    dev.write_pin(1, true).unwrap();
    assert_eq!(dev.output_levels(), 0x06);
    assert_eq!(bus.latch(), 0xF6);
    assert_eq!(bus.writes(), vec![0xF4, 0xF6]);
    bus.clear_log();

    // Atomic masked update on low nibble (bits 0..=3 -> 0b1001 = 0x09).
    // Even if values tries to clear input bits 4..=7, wire preserves them high.
    dev.write_masked(0xFF, 0x09).unwrap();
    assert_eq!(dev.output_levels(), 0x09);
    assert_eq!(bus.latch(), 0xF9);
    assert_eq!(bus.writes(), vec![0xF9]);
    bus.clear_log();

    // Switching output pin 1 (currently driven low in output_levels) to Input
    // MUST immediately release bit 1 high on the wire!
    assert_eq!(dev.output_levels() & (1 << 1), 0);
    assert_eq!(bus.latch() & (1 << 1), 0);
    dev.set_pin_direction(1, PinDirection::Input).unwrap();
    assert_eq!(dev.output_mask(), 0x0D);
    assert_eq!(bus.latch(), compute_wire_byte(0x0D, 0x09));
    assert_eq!(bus.latch(), 0xFB);
    assert_eq!(bus.writes(), vec![0xFB]);
    bus.clear_log();

    // Switching the whole port to all inputs immediately releases every pin high.
    dev.set_port_direction(0x00).unwrap();
    assert_eq!(dev.output_mask(), 0x00);
    assert_eq!(bus.latch(), 0xFF);
    assert_eq!(bus.writes(), vec![0xFF]);
    bus.clear_log();

    // Masked reads sample external open-drain pulls accurately.
    bus.set_external_inputs(0b1010_0101);
    assert_eq!(dev.read_port(), Ok(0xA5));
    assert_eq!(dev.read_masked(0x0F), Ok(0x05));
    assert_eq!(dev.read_masked(0xF0), Ok(0xA0));
    assert_eq!(dev.read_pin(0), Ok(true));
    assert_eq!(dev.read_pin(1), Ok(false));
    assert_eq!(dev.read_pin(7), Ok(true));

    // write_raw writes the exact byte without applying output_mask and syncs output_levels.
    dev.write_raw(0x3C).unwrap();
    assert_eq!(bus.latch(), 0x3C);
    assert_eq!(dev.output_levels(), 0x3C);
    assert_eq!(bus.writes(), vec![0x3C]);
}

#[test]
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = PcfMockI2c::new(DEFAULT_ADDRESS);
    let mut dev = Pcf8574::with_default_address(bus.clone());
    dev.init(0x0F, 0x05).unwrap();
    assert_eq!(bus.latch(), 0xF5);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.init(0xFF, 0x00), Err(Status::BUSY));
    assert_eq!(dev.output_mask(), 0x0F);
    assert_eq!(dev.output_levels(), 0x05);
    assert_eq!(bus.latch(), 0xF5);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_pin_direction(0, PinDirection::Input),
        Err(Status::BUSY)
    );
    assert_eq!(dev.output_mask(), 0x0F);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_port_direction(0xFF), Err(Status::BUSY));
    assert_eq!(dev.output_mask(), 0x0F);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_pin(1, true), Err(Status::BUSY));
    assert_eq!(dev.output_levels(), 0x05);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_port(0xAA), Err(Status::BUSY));
    assert_eq!(dev.output_levels(), 0x05);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_masked(0x0F, 0x0A), Err(Status::BUSY));
    assert_eq!(dev.output_levels(), 0x05);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_raw(0x00), Err(Status::BUSY));
    assert_eq!(dev.output_levels(), 0x05);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_port(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_pin(0), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_masked(0xFF), Err(Status::BUSY));
}

#[test]
fn polymorphic_io_expander_and_steady_state_allocate_nothing() {
    fn drive_dyn(exp: &mut dyn IoExpander) -> u16 {
        assert_eq!(exp.pin_count(), PIN_COUNT);
        // Upper bits of u16 masks are ignored; only low 8 bits apply.
        exp.set_port_direction(0xFF0F).unwrap();
        exp.set_pin_direction(4, PinDirection::Output).unwrap();
        exp.write_port(0xFF05).unwrap();
        exp.write_pin(4, true).unwrap();
        assert_eq!(exp.read_pin(0), Ok(true));
        assert_eq!(exp.read_pin(1), Ok(false));
        assert_eq!(exp.read_pin(6), Ok(false));
        exp.read_port().unwrap()
    }

    let addr = MAX_ADDRESS;
    let bus = PcfMockI2c::new(addr);
    bus.set_external_inputs(0b1011_1111);
    let mut dev = Pcf8574::new(bus.clone(), addr).unwrap();

    // Warm up before turning off logging and counting allocations.
    assert_eq!(drive_dyn(&mut dev), 0xB5);
    assert_eq!(bus.latch(), 0xF5);
    dev.write_masked(0x0F, 0x0A).unwrap();
    assert_eq!(dev.read_masked(0xF0), Ok(0xB0));
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        let p = drive_dyn(&mut dev);
        dev.write_masked(0x0F, 0x0A).unwrap();
        let _ = dev.read_masked(0xF0).unwrap();
        p
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0xB5);
}
