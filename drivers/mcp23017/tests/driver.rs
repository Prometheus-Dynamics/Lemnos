use lemnos_driver_mcp23017::{
    BASE_ADDRESS, DEFAULT_ADDRESS, InterruptConfig, InterruptMode, IoConfig, IoExpander,
    MAX_ADDRESS, Mcp23017, PIN_COUNT, PinDirection, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_mcp23017(addr: u8) -> MockI2c {
    // Bank-0 reset defaults (0x00..=0x15): IODIRA/B = 0xFF, all other registers = 0x00.
    let mut regs = [0u8; 0x16];
    regs[usize::from(reg::IODIRA)] = 0xFF;
    regs[usize::from(reg::IODIRB)] = 0xFF;
    // Sampled GPIOA/GPIOB inputs for read tests.
    regs[usize::from(reg::GPIOA)] = 0b1010_0101;
    regs[usize::from(reg::GPIOB)] = 0b0101_1010;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
}

#[test]
fn rejects_out_of_range_addresses_and_pins() {
    let bus = mock_mcp23017(DEFAULT_ADDRESS);

    assert_eq!(
        Mcp23017::new(bus.clone(), 0x1F).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Mcp23017::new(bus.clone(), 0x28).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in BASE_ADDRESS..=MAX_ADDRESS {
        let dev = Mcp23017::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.iodir_shadow(), 0xFFFF);
        assert_eq!(dev.output_shadow(), 0x0000);
        assert_eq!(dev.pullup_shadow(), 0x0000);
        assert_eq!(dev.polarity_shadow(), 0x0000);
    }

    let mut dev = Mcp23017::with_default_address(bus);
    assert_eq!(
        dev.set_pin_direction(16, PinDirection::Output),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write_pin(16, true), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.read_pin(16), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_pin_pullup(16, true), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write_pin(255, false), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn glitch_free_init_and_direction_polarity_inversion() {
    let bus = mock_mcp23017(DEFAULT_ADDRESS);
    let mut dev = Mcp23017::with_default_address(bus.clone());

    let cfg = IoConfig::new()
        .with_mirror_interrupts(true)
        .with_open_drain_int(true);
    // Outputs: Port A low nibble (0x0F) and Port B high nibble (0xF0) -> output_mask = 0xF00F.
    // Hardware IODIR = !0xF00F = 0x0FF0 -> IODIRA = 0xF0, IODIRB = 0x0F.
    let output_mask = 0xF00Fu16;
    let initial_outputs = 0xA005u16;
    dev.init(cfg, output_mask, initial_outputs).unwrap();

    // Verify exact glitch-free order: IOCONA -> OLATA/B -> IODIRA/B.
    let transfers = bus.transfers();
    assert_eq!(transfers.len(), 3);
    assert_eq!(
        transfers[0].ops,
        vec![MockOp::Write(vec![
            reg::IOCONA,
            reg::IOCON_MIRROR | reg::IOCON_ODR
        ])]
    );
    assert_eq!(
        transfers[1].ops,
        vec![MockOp::Write(vec![reg::OLATA, 0x05, 0xA0])]
    );
    assert_eq!(
        transfers[2].ops,
        vec![MockOp::Write(vec![reg::IODIRA, 0xF0, 0x0F])]
    );

    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::IOCONA)),
        reg::IOCON_MIRROR | reg::IOCON_ODR
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OLATA)), 0x05);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::OLATB)), 0xA0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRA)), 0xF0);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRB)), 0x0F);
    assert_eq!(dev.output_shadow(), initial_outputs);
    assert_eq!(dev.iodir_shadow(), !output_mask);
    assert_eq!(dev.read_olat(), Ok(initial_outputs));

    // Contract IoExpander::set_port_direction uses 1 = output; hardware IODIRA/B uses 1 = input.
    let exp: &mut dyn IoExpander = &mut dev;
    assert_eq!(exp.pin_count(), PIN_COUNT);
    exp.set_port_direction(0x1234).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRA)),
        !0x34u8
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::IODIRB)),
        !0x12u8
    );
}

#[test]
fn single_pin_and_masked_ops_across_port_a_and_port_b() {
    let bus = mock_mcp23017(DEFAULT_ADDRESS);
    let mut dev = Mcp23017::with_default_address(bus.clone());
    dev.init(IoConfig::default(), 0xFFFF, 0x0000).unwrap();
    bus.clear_log();

    // Single-pin direction updates touch only IODIRA (pin 3) or IODIRB (pin 11).
    dev.set_pin_direction(3, PinDirection::Input).unwrap();
    dev.set_pin_direction(11, PinDirection::Input).unwrap();
    assert_eq!(dev.iodir_shadow(), (1 << 3) | (1 << 11));
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::IODIRA, 1 << 3])]);
    assert_eq!(log[1].ops, vec![MockOp::Write(vec![reg::IODIRB, 1 << 3])]);
    bus.clear_log();

    // Single-pin writes touch only OLATA (pin 2) or OLATB (pin 14).
    dev.write_pin(2, true).unwrap();
    dev.write_pin(14, true).unwrap();
    assert_eq!(dev.output_shadow(), (1 << 2) | (1 << 14));
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OLATA, 1 << 2])]);
    assert_eq!(log[1].ops, vec![MockOp::Write(vec![reg::OLATB, 1 << 6])]);
    bus.clear_log();

    // write_masked affecting only Port A does a single-byte OLATA write.
    dev.write_masked(0x000F, 0x0009).unwrap();
    assert_eq!(dev.output_shadow(), 0x4009);
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OLATA, 0x09])]);
    bus.clear_log();

    // write_masked affecting only Port B does a single-byte OLATB write.
    dev.write_masked(0xF000, 0x3000).unwrap();
    assert_eq!(dev.output_shadow(), 0x3009);
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OLATB, 0x30])]);
    bus.clear_log();

    // write_masked affecting both ports does one sequential 2-byte OLATA/OLATB write.
    dev.write_masked(0x0F30, 0x0520).unwrap();
    assert_eq!(dev.output_shadow(), 0x3529);
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::OLATA, 0x29, 0x35])]
    );
    bus.clear_log();

    // write_masked with no net bit change performs zero bus transfers.
    dev.write_masked(0x000F, 0x0009).unwrap();
    assert!(bus.transfers().is_empty());

    // Sampled reads across Port A (0b1010_0101 = 0xA5) and Port B (0b0101_1010 = 0x5A).
    assert_eq!(dev.read_port(), Ok(0x5AA5));
    assert_eq!(dev.read_masked(0x0FF0), Ok(0x0AA0));
    assert_eq!(dev.read_pin(0), Ok(true));
    assert_eq!(dev.read_pin(1), Ok(false));
    assert_eq!(dev.read_pin(7), Ok(true));
    assert_eq!(dev.read_pin(8), Ok(false));
    assert_eq!(dev.read_pin(9), Ok(true));
    assert_eq!(dev.read_pin(14), Ok(true));
    assert_eq!(dev.read_pin(15), Ok(false));
}

#[test]
fn pullups_polarity_and_interrupt_on_change() {
    let addr = 0x25;
    let bus = mock_mcp23017(addr)
        .with_registers(addr, u16::from(reg::INTFA), &[0x12, 0x84])
        .with_registers(addr, u16::from(reg::INTCAPA), &[0x34, 0xC6]);
    let mut dev = Mcp23017::new(bus.clone(), addr).unwrap();

    // Pull-ups (full 16-bit and single-pin).
    dev.set_pullups(0x0F05).unwrap();
    assert_eq!(dev.pullup_shadow(), 0x0F05);
    assert_eq!(bus.register(addr, u16::from(reg::GPPUA)), 0x05);
    assert_eq!(bus.register(addr, u16::from(reg::GPPUB)), 0x0F);

    dev.set_pin_pullup(7, true).unwrap();
    dev.set_pin_pullup(8, false).unwrap();
    assert_eq!(dev.pullup_shadow(), 0x0E85);
    assert_eq!(bus.register(addr, u16::from(reg::GPPUA)), 0x85);
    assert_eq!(bus.register(addr, u16::from(reg::GPPUB)), 0x0E);

    // Input polarity inversion.
    dev.set_polarity(0xAA55).unwrap();
    assert_eq!(dev.polarity_shadow(), 0xAA55);
    assert_eq!(bus.register(addr, u16::from(reg::IPOLA)), 0x55);
    assert_eq!(bus.register(addr, u16::from(reg::IPOLB)), 0xAA);

    // Interrupt-on-change configuration: DEFVAL -> INTCON -> GPINTEN.
    bus.clear_log();
    let icfg = InterruptConfig::new()
        .with_pin(1, InterruptMode::OnChange)
        .with_pin(
            4,
            InterruptMode::CompareDefval {
                expected_high: true,
            },
        )
        .with_pin(
            10,
            InterruptMode::CompareDefval {
                expected_high: false,
            },
        )
        .with_pin(15, InterruptMode::OnChange);
    dev.configure_interrupts(icfg).unwrap();

    let log = bus.transfers();
    assert_eq!(log.len(), 3);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::DEFVALA, 0x10, 0x00])]
    );
    assert_eq!(
        log[1].ops,
        vec![MockOp::Write(vec![reg::INTCONA, 0x10, 0x04])]
    );
    assert_eq!(
        log[2].ops,
        vec![MockOp::Write(vec![reg::GPINTENA, 0x12, 0x84])]
    );

    assert_eq!(dev.read_interrupt_flags(), Ok(0x8412));
    assert_eq!(dev.read_interrupt_capture(), Ok(0xC634));
}

#[test]
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = mock_mcp23017(DEFAULT_ADDRESS);
    let mut dev = Mcp23017::with_default_address(bus.clone());
    dev.init(IoConfig::default(), 0x00FF, 0x0055).unwrap();
    dev.set_pullups(0x00AA).unwrap();
    dev.set_polarity(0x0033).unwrap();

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_pin_direction(0, PinDirection::Input),
        Err(Status::BUSY)
    );
    assert_eq!(dev.iodir_shadow(), 0xFF00);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_port_direction(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.iodir_shadow(), 0xFF00);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_pin(1, true), Err(Status::BUSY));
    assert_eq!(dev.output_shadow(), 0x0055);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_port(0xBEEF), Err(Status::BUSY));
    assert_eq!(dev.output_shadow(), 0x0055);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_masked(0xFFFF, 0xAAAA), Err(Status::BUSY));
    assert_eq!(dev.output_shadow(), 0x0055);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_pullups(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.pullup_shadow(), 0x00AA);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_pin_pullup(12, true), Err(Status::BUSY));
    assert_eq!(dev.pullup_shadow(), 0x00AA);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_polarity(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.polarity_shadow(), 0x0033);
}

#[test]
fn polymorphic_io_expander_and_steady_state_allocate_nothing() {
    fn drive_dyn(exp: &mut dyn IoExpander) -> u16 {
        assert_eq!(exp.pin_count(), 16);
        exp.set_port_direction(0x0F0F).unwrap();
        exp.set_pin_direction(12, PinDirection::Output).unwrap();
        exp.write_port(0x0503).unwrap();
        exp.write_pin(12, true).unwrap();
        assert_eq!(exp.read_pin(0), Ok(true));
        assert_eq!(exp.read_pin(14), Ok(true));
        exp.read_port().unwrap()
    }

    let addr = MAX_ADDRESS;
    let bus = mock_mcp23017(addr);
    let mut dev = Mcp23017::new(bus.clone(), addr).unwrap();

    // Warm up mock BTreeMap entries before counting allocations.
    assert_eq!(drive_dyn(&mut dev), 0x5AA5);
    dev.write_masked(0x00F0, 0x0060).unwrap();
    assert_eq!(dev.read_masked(0x00FF), Ok(0x00A5));
    assert_eq!(bus.register(addr, u16::from(reg::IODIRA)), !0x0Fu8);
    assert_eq!(bus.register(addr, u16::from(reg::IODIRB)), !0x1Fu8);
    assert_eq!(bus.register(addr, u16::from(reg::OLATA)), 0x63);
    assert_eq!(bus.register(addr, u16::from(reg::OLATB)), 0x15);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        let p = drive_dyn(&mut dev);
        dev.write_masked(0x00F0, 0x0060).unwrap();
        let _ = dev.read_masked(0xFF00).unwrap();
        p
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0x5AA5);
}
