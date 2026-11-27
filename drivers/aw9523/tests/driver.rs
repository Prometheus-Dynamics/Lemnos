use lemnos_driver_aw9523::{
    Aw9523, BASE_ADDRESS, CHIP_ID, CurrentRange, DEFAULT_ADDRESS, GlobalConfig, IoExpander,
    MAX_ADDRESS, PIN_COUNT, PinDirection, PinMode, Port0Mode, Status, pin_to_dim_reg, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_aw9523(addr: u8) -> MockI2c {
    let mut regs = [0u8; 0x80];
    // Sampled inputs on Port 0 and Port 1.
    regs[usize::from(reg::INPUT_P0)] = 0b1010_0101;
    regs[usize::from(reg::INPUT_P1)] = 0b0101_1010;
    // Power-on defaults.
    regs[usize::from(reg::CONFIG_P0)] = 0xFF;
    regs[usize::from(reg::CONFIG_P1)] = 0xFF;
    regs[usize::from(reg::INT_P0)] = 0xFF;
    regs[usize::from(reg::INT_P1)] = 0xFF;
    regs[usize::from(reg::ID)] = CHIP_ID;
    regs[usize::from(reg::GCR)] = 0x00;
    regs[usize::from(reg::LED_MODE_P0)] = 0xFF;
    regs[usize::from(reg::LED_MODE_P1)] = 0xFF;
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, 0x00, &regs)
}

#[test]
fn rejects_out_of_range_addresses_and_pins() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);

    assert_eq!(
        Aw9523::new(bus.clone(), 0x57).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Aw9523::new(bus.clone(), 0x5C).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    for addr in BASE_ADDRESS..=MAX_ADDRESS {
        let dev = Aw9523::new(bus.clone(), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.config_shadow(), 0xFFFF);
        assert_eq!(dev.output_shadow(), 0x0000);
        assert_eq!(dev.led_mode_shadow(), 0xFFFF);
        assert_eq!(dev.int_mask_shadow(), 0xFFFF);
        assert_eq!(dev.gcr_shadow(), 0x00);
    }

    let mut dev = Aw9523::with_default_address(bus);
    assert_eq!(
        dev.set_pin_direction(16, PinDirection::Output),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.write_pin(16, true), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.read_pin(16), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.set_pin_mode(16, PinMode::Led),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_led_dim(16, 128), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.write_pin(255, false), Err(Status::INVALID_ARGUMENT));
}

#[test]
fn probe_and_soft_reset_verify_chip_id_and_restore_defaults() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());

    assert_eq!(dev.read_chip_id(), Ok(CHIP_ID));
    assert_eq!(dev.probe(), Ok(CHIP_ID));

    // Mutate all shadow state before soft reset.
    let cfg = GlobalConfig::new()
        .with_port0_mode(Port0Mode::PushPull)
        .with_current_range(CurrentRange::Half);
    dev.init(cfg, 0x0F0F, 0x0A05).unwrap();
    dev.set_led_mode_mask(0x00F0).unwrap();
    dev.set_interrupt_enable_mask(0xF000).unwrap();
    assert_eq!(dev.gcr_shadow(), reg::GCR_P0_PUSH_PULL | 0x02);
    assert_eq!(dev.config_shadow(), !0x0F0Fu16);
    assert_eq!(dev.output_shadow(), 0x0A05);
    assert_eq!(dev.led_mode_shadow(), !0x00F0u16);
    assert_eq!(dev.int_mask_shadow(), !0xF000u16);

    bus.clear_log();
    dev.soft_reset().unwrap();
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::SOFT_RESET, 0x00])]);
    assert_eq!(dev.config_shadow(), 0xFFFF);
    assert_eq!(dev.output_shadow(), 0x0000);
    assert_eq!(dev.led_mode_shadow(), 0xFFFF);
    assert_eq!(dev.int_mask_shadow(), 0xFFFF);
    assert_eq!(dev.gcr_shadow(), 0x00);

    // Wrong chip ID returns NO_DEVICE.
    let bad_bus =
        mock_aw9523(DEFAULT_ADDRESS).with_registers(DEFAULT_ADDRESS, u16::from(reg::ID), &[0x99]);
    let mut bad_dev = Aw9523::with_default_address(bad_bus);
    assert_eq!(bad_dev.read_chip_id(), Ok(0x99));
    assert_eq!(bad_dev.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        bad_dev.init(GlobalConfig::default(), 0xFFFF, 0x0000),
        Err(Status::NO_DEVICE)
    );
}

#[test]
fn global_config_encodes_port0_mode_and_all_current_ranges() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());

    let cases = [
        (Port0Mode::OpenDrain, CurrentRange::Full, 0x00u8, 37_000u32),
        (
            Port0Mode::OpenDrain,
            CurrentRange::ThreeQuarters,
            0x01,
            27_750,
        ),
        (Port0Mode::OpenDrain, CurrentRange::Half, 0x02, 18_500),
        (Port0Mode::OpenDrain, CurrentRange::Quarter, 0x03, 9_250),
        (Port0Mode::PushPull, CurrentRange::Full, 0x10, 37_000),
        (
            Port0Mode::PushPull,
            CurrentRange::ThreeQuarters,
            0x11,
            27_750,
        ),
        (Port0Mode::PushPull, CurrentRange::Half, 0x12, 18_500),
        (Port0Mode::PushPull, CurrentRange::Quarter, 0x13, 9_250),
    ];

    for (mode, range, expected_gcr, expected_ua) in cases {
        let cfg = GlobalConfig::new()
            .with_port0_mode(mode)
            .with_current_range(range);
        assert_eq!(cfg.encode_gcr(), expected_gcr);
        assert_eq!(range.max_current_ua(), expected_ua);
        dev.set_global_config(cfg).unwrap();
        assert_eq!(dev.gcr_shadow(), expected_gcr);
        assert_eq!(
            bus.register(DEFAULT_ADDRESS, u16::from(reg::GCR)),
            expected_gcr
        );
    }
}

#[test]
fn glitch_free_init_and_register_polarity_inversion() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());

    let cfg = GlobalConfig::new()
        .with_port0_mode(Port0Mode::PushPull)
        .with_current_range(CurrentRange::ThreeQuarters);
    // Outputs: P0 low nibble (0x0F) and P1 high nibble (0xF0) -> output_mask = 0xF00F.
    // Hardware CONFIG = !0xF00F = 0x0FF0 -> CONFIG_P0 = 0xF0, CONFIG_P1 = 0x0F.
    let output_mask = 0xF00Fu16;
    let initial_outputs = 0xA005u16;
    dev.init(cfg, output_mask, initial_outputs).unwrap();

    // Verify exact order: probe(ID) -> GCR -> LED_MODE_P0/P1 -> OUTPUT_P0/P1 -> CONFIG_P0/P1.
    let transfers = bus.transfers();
    assert_eq!(transfers.len(), 8);
    assert_eq!(
        transfers[0].ops,
        vec![MockOp::Write(vec![reg::ID]), MockOp::Read(1)]
    );
    assert_eq!(
        transfers[1].ops,
        vec![MockOp::Write(vec![reg::GCR, reg::GCR_P0_PUSH_PULL | 0x01])]
    );
    assert_eq!(
        transfers[2].ops,
        vec![MockOp::Write(vec![reg::LED_MODE_P0, 0xFF])]
    );
    assert_eq!(
        transfers[3].ops,
        vec![MockOp::Write(vec![reg::LED_MODE_P1, 0xFF])]
    );
    assert_eq!(
        transfers[4].ops,
        vec![MockOp::Write(vec![reg::OUTPUT_P0, 0x05])]
    );
    assert_eq!(
        transfers[5].ops,
        vec![MockOp::Write(vec![reg::OUTPUT_P1, 0xA0])]
    );
    assert_eq!(
        transfers[6].ops,
        vec![MockOp::Write(vec![reg::CONFIG_P0, 0xF0])]
    );
    assert_eq!(
        transfers[7].ops,
        vec![MockOp::Write(vec![reg::CONFIG_P1, 0x0F])]
    );

    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::GCR)),
        reg::GCR_P0_PUSH_PULL | 0x01
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LED_MODE_P0)),
        0xFF
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LED_MODE_P1)),
        0xFF
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_P0)),
        0x05
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OUTPUT_P1)),
        0xA0
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P0)),
        0xF0
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P1)),
        0x0F
    );
    assert_eq!(dev.output_shadow(), initial_outputs);
    assert_eq!(dev.config_shadow(), !output_mask);
    assert_eq!(dev.led_mode_shadow(), 0xFFFF);

    // CONFIG polarity via IoExpander contract: bit 1 = output -> hardware 0.
    let exp: &mut dyn IoExpander = &mut dev;
    assert_eq!(exp.pin_count(), PIN_COUNT);
    exp.set_port_direction(0x1234).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P0)),
        !0x34u8
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG_P1)),
        !0x12u8
    );

    // LED_MODE polarity: bit 1 in led_mask selects LED -> hardware 0.
    dev.set_led_mode_mask(0xA53C).unwrap();
    assert_eq!(dev.led_mode_shadow(), !0xA53Cu16);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LED_MODE_P0)),
        !0x3Cu8
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LED_MODE_P1)),
        !0xA5u8
    );

    // Single-pin LED/GPIO toggles touch only the target port.
    bus.clear_log();
    dev.set_pin_mode(0, PinMode::Led).unwrap();
    dev.set_pin_mode(15, PinMode::Gpio).unwrap();
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::LED_MODE_P0, !0x3Du8])]
    );
    assert_eq!(
        log[1].ops,
        vec![MockOp::Write(vec![reg::LED_MODE_P1, !0x25u8])]
    );

    // INT polarity: bit 1 in enable_mask enables interrupt -> hardware 0.
    dev.set_interrupt_enable_mask(0x8142).unwrap();
    assert_eq!(dev.int_mask_shadow(), !0x8142u16);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_P0)),
        !0x42u8
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::INT_P1)),
        !0x81u8
    );
}

#[test]
fn led_dim_register_mapping_matches_all_16_pins() {
    let expected_regs: [u8; 16] = [
        0x24, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2A, 0x2B, // P0_0..=P0_7
        0x20, 0x21, 0x22, 0x23, // P1_0..=P1_3
        0x2C, 0x2D, 0x2E, 0x2F, // P1_4..=P1_7
    ];

    let addr = 0x5A;
    let bus = mock_aw9523(addr);
    let mut dev = Aw9523::new(bus.clone(), addr).unwrap();

    // Verify single-pin set_led_dim for all 16 pins.
    for (pin, &expected_reg) in expected_regs.iter().enumerate() {
        assert_eq!(pin_to_dim_reg(pin as u8), Some(expected_reg));
        let level = 0x10u8 + (pin as u8) * 7;
        dev.set_led_dim(pin as u8, level).unwrap();
        assert_eq!(bus.register(addr, u16::from(expected_reg)), level);
    }

    // Verify set_all_led_dim writes each pin's exact DIM register.
    let mut levels = [0u8; 16];
    for (pin, slot) in levels.iter_mut().enumerate() {
        *slot = 0xF0u8 - (pin as u8) * 5;
    }
    bus.clear_log();
    dev.set_all_led_dim(&levels).unwrap();
    let log = bus.transfers();
    assert_eq!(log.len(), 16);
    for (pin, &expected_reg) in expected_regs.iter().enumerate() {
        assert_eq!(
            log[pin].ops,
            vec![MockOp::Write(vec![expected_reg, levels[pin]])]
        );
        assert_eq!(bus.register(addr, u16::from(expected_reg)), levels[pin]);
    }
}

#[test]
fn single_pin_and_masked_ops_across_port0_and_port1() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());
    dev.init(GlobalConfig::default(), 0xFFFF, 0x0000).unwrap();
    bus.clear_log();

    // Single-pin direction updates touch only CONFIG_P0 or CONFIG_P1.
    dev.set_pin_direction(3, PinDirection::Input).unwrap();
    dev.set_pin_direction(11, PinDirection::Input).unwrap();
    assert_eq!(dev.config_shadow(), (1 << 3) | (1 << 11));
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::CONFIG_P0, 1 << 3])]
    );
    assert_eq!(
        log[1].ops,
        vec![MockOp::Write(vec![reg::CONFIG_P1, 1 << 3])]
    );
    bus.clear_log();

    // Single-pin writes touch only OUTPUT_P0 or OUTPUT_P1.
    dev.write_pin(2, true).unwrap();
    dev.write_pin(14, true).unwrap();
    assert_eq!(dev.output_shadow(), (1 << 2) | (1 << 14));
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(
        log[0].ops,
        vec![MockOp::Write(vec![reg::OUTPUT_P0, 1 << 2])]
    );
    assert_eq!(
        log[1].ops,
        vec![MockOp::Write(vec![reg::OUTPUT_P1, 1 << 6])]
    );
    bus.clear_log();

    // write_masked touching only Port 0 does one OUTPUT_P0 write.
    dev.write_masked(0x000F, 0x0009).unwrap();
    assert_eq!(dev.output_shadow(), 0x4009);
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OUTPUT_P0, 0x09])]);
    bus.clear_log();

    // write_masked touching only Port 1 does one OUTPUT_P1 write.
    dev.write_masked(0xF000, 0x3000).unwrap();
    assert_eq!(dev.output_shadow(), 0x3009);
    let log = bus.transfers();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OUTPUT_P1, 0x30])]);
    bus.clear_log();

    // write_masked touching both ports writes OUTPUT_P0 and OUTPUT_P1.
    dev.write_masked(0x0F30, 0x0520).unwrap();
    assert_eq!(dev.output_shadow(), 0x3529);
    let log = bus.transfers();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].ops, vec![MockOp::Write(vec![reg::OUTPUT_P0, 0x29])]);
    assert_eq!(log[1].ops, vec![MockOp::Write(vec![reg::OUTPUT_P1, 0x35])]);
    bus.clear_log();

    // write_masked with no net bit change performs zero bus transfers.
    dev.write_masked(0x000F, 0x0009).unwrap();
    assert!(bus.transfers().is_empty());

    // Sampled reads across Port 0 (0xA5) and Port 1 (0x5A).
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
fn bus_errors_propagate_and_roll_back_shadows() {
    let bus = mock_aw9523(DEFAULT_ADDRESS);
    let mut dev = Aw9523::with_default_address(bus.clone());
    dev.init(GlobalConfig::default(), 0x00FF, 0x0055).unwrap();
    dev.set_led_mode_mask(0x00AA).unwrap();
    dev.set_interrupt_enable_mask(0x0033).unwrap();

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_global_config(
            GlobalConfig::new()
                .with_port0_mode(Port0Mode::OpenDrain)
                .with_current_range(CurrentRange::Quarter)
        ),
        Err(Status::BUSY)
    );
    assert_eq!(dev.gcr_shadow(), reg::GCR_P0_PUSH_PULL);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_pin_mode(0, PinMode::Led), Err(Status::BUSY));
    assert_eq!(dev.led_mode_shadow(), !0x00AAu16);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_led_mode_mask(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.led_mode_shadow(), !0x00AAu16);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_pin_direction(0, PinDirection::Input),
        Err(Status::BUSY)
    );
    assert_eq!(dev.config_shadow(), 0xFF00);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_port_direction(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.config_shadow(), 0xFF00);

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
    assert_eq!(dev.set_interrupt_enable_mask(0xFFFF), Err(Status::BUSY));
    assert_eq!(dev.int_mask_shadow(), !0x0033u16);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.soft_reset(), Err(Status::BUSY));
    assert_eq!(dev.output_shadow(), 0x0055);
    assert_eq!(dev.config_shadow(), 0xFF00);
    assert_eq!(dev.gcr_shadow(), reg::GCR_P0_PUSH_PULL);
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
    let bus = mock_aw9523(addr);
    let mut dev = Aw9523::new(bus.clone(), addr).unwrap();

    // Warm up mock register storage before counting allocations.
    assert_eq!(drive_dyn(&mut dev), 0x5AA5);
    dev.write_masked(0x00F0, 0x0060).unwrap();
    assert_eq!(dev.read_masked(0x00FF), Ok(0x00A5));
    dev.set_led_dim(0, 128).unwrap();
    dev.set_led_dim(8, 64).unwrap();
    dev.set_led_dim(12, 32).unwrap();
    assert_eq!(bus.register(addr, u16::from(reg::CONFIG_P0)), !0x0Fu8);
    assert_eq!(bus.register(addr, u16::from(reg::CONFIG_P1)), !0x1Fu8);
    assert_eq!(bus.register(addr, u16::from(reg::OUTPUT_P0)), 0x63);
    assert_eq!(bus.register(addr, u16::from(reg::OUTPUT_P1)), 0x15);
    bus.set_logging(false);

    let (port, allocs) = allocations(|| {
        let p = drive_dyn(&mut dev);
        dev.write_masked(0x00F0, 0x0060).unwrap();
        let _ = dev.read_masked(0xFF00).unwrap();
        dev.set_led_dim(0, 200).unwrap();
        dev.set_led_dim(8, 100).unwrap();
        dev.set_led_dim(12, 50).unwrap();
        p
    });
    assert_eq!(allocs, 0);
    assert_eq!(port, 0x5AA5);
}
