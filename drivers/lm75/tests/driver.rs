use lemnos_driver_lm75::{
    Config, DEFAULT_ADDRESS, FaultQueue, Lm75, MAX_ADDRESS, MIN_ADDRESS, OsMode, OsPolarity,
    Status, TempSensor, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOC: Counting = Counting;

fn mock_lm75(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_word_register(addr, reg::TEMP, &0x1900u16.to_be_bytes())
        .with_word_register(addr, reg::CONF, &[reg::CONF_DEFAULT])
        .with_word_register(addr, reg::THYST, &reg::THYST_DEFAULT.to_be_bytes())
        .with_word_register(addr, reg::TOS, &reg::TOS_DEFAULT.to_be_bytes())
}

fn set_temp_raw(bus: &MockI2c, addr: u8, raw: u16) {
    let _ = bus
        .clone()
        .with_word_register(addr, reg::TEMP, &raw.to_be_bytes());
}

fn conf_reg(bus: &MockI2c, addr: u8) -> u8 {
    bus.register(addr, u16::from(reg::CONF) << 8)
}

fn word_reg(bus: &MockI2c, addr: u8, reg_addr: u8) -> u16 {
    let base = u16::from(reg_addr) << 8;
    u16::from_be_bytes([bus.register(addr, base), bus.register(addr, base | 1)])
}

#[test]
fn validates_hardware_address_range_and_accessors() {
    let bus = mock_lm75(DEFAULT_ADDRESS);
    assert_eq!(
        Lm75::new(bus.clone(), 0x47).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Lm75::new(bus.clone(), 0x50).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    for addr in MIN_ADDRESS..=MAX_ADDRESS {
        let mut dev = Lm75::new(mock_lm75(addr), addr).unwrap();
        assert_eq!(dev.address(), addr);
        assert_eq!(dev.config(), Config::default());
        assert_eq!(dev.conf_shadow(), reg::CONF_DEFAULT);
        assert!(!dev.is_shutdown());
        let _ = dev.bus();
        let _ = dev.bus_mut();
        let released = dev.release();
        assert_eq!(word_reg(&released, addr, reg::TOS), reg::TOS_DEFAULT);
    }

    let default_dev = Lm75::with_default_address(bus);
    assert_eq!(default_dev.address(), MIN_ADDRESS);
}

#[test]
fn init_config_rmw_and_shadow_rollback_on_bus_error() {
    let bus = mock_lm75(DEFAULT_ADDRESS);
    let mut dev = Lm75::with_default_address(bus.clone());

    let cfg = Config {
        fault_queue: FaultQueue::F4,
        os_polarity: OsPolarity::ActiveHigh,
        os_mode: OsMode::Interrupt,
        shutdown: false,
    };
    dev.init(cfg).unwrap();
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x16);
    assert_eq!(dev.conf_shadow(), 0x16);
    assert_eq!(dev.config(), cfg);
    assert!(!dev.is_shutdown());
    assert_eq!(dev.read_config(), Ok(cfg));

    // Verify exact 2-byte I2C write frame for CONF.
    let transfers = bus.transfers();
    assert_eq!(transfers[0].ops, vec![MockOp::Write(vec![reg::CONF, 0x16])]);

    // RMW individual fields via cached shadow byte.
    dev.set_shutdown(true).unwrap();
    assert!(dev.is_shutdown());
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x17);

    dev.set_os_mode(OsMode::Comparator).unwrap();
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x15);

    dev.set_os_polarity(OsPolarity::ActiveLow).unwrap();
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x11);

    dev.set_fault_queue(FaultQueue::F2).unwrap();
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x09);

    dev.set_shutdown(false).unwrap();
    assert!(!dev.is_shutdown());
    assert_eq!(conf_reg(&bus, DEFAULT_ADDRESS), 0x08);
    assert_eq!(dev.conf_shadow(), 0x08);

    // Every config mutation rolls back shadow state when the bus returns Busy.
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.write_config(cfg), Err(Status::BUSY));
    assert_eq!(dev.conf_shadow(), 0x08);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_shutdown(true), Err(Status::BUSY));
    assert!(!dev.is_shutdown());
    assert_eq!(dev.conf_shadow(), 0x08);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_os_mode(OsMode::Interrupt), Err(Status::BUSY));
    assert_eq!(dev.conf_shadow(), 0x08);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(
        dev.set_os_polarity(OsPolarity::ActiveHigh),
        Err(Status::BUSY)
    );
    assert_eq!(dev.conf_shadow(), 0x08);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_fault_queue(FaultQueue::F6), Err(Status::BUSY));
    assert_eq!(dev.conf_shadow(), 0x08);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_config(), Err(Status::BUSY));
    assert_eq!(dev.conf_shadow(), 0x08);
}

#[test]
fn thresholds_validate_before_touching_bus_and_round_trip() {
    let addr = 0x4A;
    let bus = mock_lm75(addr);
    let mut dev = Lm75::new(bus.clone(), addr).unwrap();

    // Power-on defaults read back cleanly (+75.0 °C / +80.0 °C).
    assert_eq!(dev.read_thyst_mc(), Ok(75_000));
    assert_eq!(dev.read_tos_mc(), Ok(80_000));

    bus.clear_log();

    // Invalid thresholds rejected before any I2C write.
    assert_eq!(
        dev.set_thresholds_mc(80_000, 80_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_thresholds_mc(85_000, 80_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_thresholds_mc(-128_500, 50_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_thresholds_mc(50_000, 128_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_tos_half_c(256), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_thyst_half_c(-257), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_tos_mc(127_501), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_thyst_mc(-128_001), Err(Status::INVALID_ARGUMENT));
    assert!(bus.transfers().is_empty());

    // Program negative and positive thresholds via both half-C and mC helpers.
    dev.set_thyst_half_c(-51).unwrap(); // -25.5 °C -> 0xE680
    dev.set_tos_half_c(160).unwrap(); // +80.0 °C -> 0x5000
    assert_eq!(word_reg(&bus, addr, reg::THYST), 0xE680);
    assert_eq!(word_reg(&bus, addr, reg::TOS), 0x5000);
    assert_eq!(dev.read_thyst_mc(), Ok(-25_500));
    assert_eq!(dev.read_tos_mc(), Ok(80_000));

    dev.set_thresholds_mc(-55_000, 62_500).unwrap();
    assert_eq!(word_reg(&bus, addr, reg::THYST), 0xC900);
    assert_eq!(word_reg(&bus, addr, reg::TOS), 0x3E80);
    assert_eq!(dev.read_thyst_mc(), Ok(-55_000));
    assert_eq!(dev.read_tos_mc(), Ok(62_500));

    dev.set_thyst_mc(10_250).unwrap(); // rounds to +10.5 °C
    dev.set_tos_mc(15_750).unwrap(); // rounds to +16.0 °C
    assert_eq!(dev.read_thyst_mc(), Ok(10_500));
    assert_eq!(dev.read_tos_mc(), Ok(16_000));
}

#[test]
fn temperature_reads_polymorphic_contract_and_error_recovery() {
    let bus = mock_lm75(DEFAULT_ADDRESS);
    let mut dev = Lm75::with_default_address(bus.clone());

    // +25.125 °C = 0x1920 (201 counts * 125 m°C = 25_125 m°C -> +25.13 °C / +25.1 °C).
    set_temp_raw(&bus, DEFAULT_ADDRESS, 0x1920);
    assert_eq!(dev.read_temp_raw(), Ok(0x1920));
    assert_eq!(dev.read_temp_mc(), Ok(25_125));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_513));
    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(2_513));
        assert_eq!(sensor.read_temp_c_x10(), Ok(251));
    }

    // Negative temperature: -25.125 °C = 0xE6E0 (-201 counts -> -25_125 m°C -> -25.13 °C / -25.1 °C).
    set_temp_raw(&bus, DEFAULT_ADDRESS, 0xE6E0);
    assert_eq!(dev.read_temp_raw(), Ok(0xE6E0));
    assert_eq!(dev.read_temp_mc(), Ok(-25_125));
    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(-2_513));
        assert_eq!(sensor.read_temp_c_x10(), Ok(-251));
    }

    // Transient bus error propagates and subsequent reads recover cleanly.
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_temp_mc(), Err(Status::BUSY));
    assert_eq!(dev.read_temp_mc(), Ok(-25_125));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let addr = MAX_ADDRESS;
    let bus = mock_lm75(addr);
    let mut dev = Lm75::new(bus.clone(), addr).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.read_temp_raw().is_ok());
        assert!(dev.read_temp_mc().is_ok());
        assert!(TempSensor::read_temp_c_x100(&mut dev).is_ok());
        assert!(TempSensor::read_temp_c_x10(&mut dev).is_ok());
        assert!(dev.read_config().is_ok());
        assert!(dev.set_fault_queue(FaultQueue::F4).is_ok());
        assert!(dev.set_os_polarity(OsPolarity::ActiveHigh).is_ok());
        assert!(dev.set_os_mode(OsMode::Interrupt).is_ok());
        assert!(dev.set_shutdown(true).is_ok());
        assert!(dev.set_shutdown(false).is_ok());
        assert!(dev.set_thresholds_mc(60_000, 70_000).is_ok());
        assert!(dev.read_thyst_mc().is_ok());
        assert!(dev.read_tos_mc().is_ok());
    });
    assert_eq!(allocs, 0);
}
