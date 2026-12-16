use lemnos_driver_emc2101::{
    DEFAULT_ADDRESS, Emc2101, FanControl, LUT_LEN, LutEntry, MANUFACTURER_ID, MAX_DUTY_PERMILLE,
    MAX_FAN_STEP, PRODUCT_ID_EMC2101, PRODUCT_ID_EMC2101_R, SensorConfig, Status, TempSensor,
    TempSource, Variant, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_emc2101(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::INT_TEMP), &[25])
        .with_registers(addr, u16::from(reg::EXT_TEMP_HI), &[25])
        .with_registers(addr, u16::from(reg::EXT_TEMP_LO), &[0x20]) // +25.125 °C
        .with_registers(addr, u16::from(reg::STATUS), &[0x00])
        .with_registers(addr, u16::from(reg::CONFIG), &[0x00])
        .with_registers(addr, u16::from(reg::TACH_LO), &[0x8C, 0x0A]) // 0x0A8C = 2700 -> 2000 RPM
        .with_registers(addr, u16::from(reg::FAN_CONFIG), &[0x00])
        .with_registers(addr, u16::from(reg::FAN_SETTING), &[0x00])
        .with_registers(addr, u16::from(reg::LUT_HYSTERESIS), &[0x04])
        .with_registers(addr, u16::from(reg::LUT_BASE), &[0u8; LUT_LEN * 2])
        .with_registers(addr, u16::from(reg::PRODUCT_ID), &[PRODUCT_ID_EMC2101])
        .with_registers(addr, u16::from(reg::MANUFACTURER_ID), &[MANUFACTURER_ID])
        .with_registers(addr, u16::from(reg::REVISION), &[0x01])
}

#[test]
fn address_validation_constructors_and_accessors() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Emc2101::new(bus.clone(), SensorConfig::new().with_address(bad)).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Emc2101::new(bus.clone(), SensorConfig::new().with_address(0x08)).unwrap();
    assert_eq!(dev_min.address(), 0x08);

    let dev_max = Emc2101::new(bus.clone(), SensorConfig::new().with_address(0x77)).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = Emc2101::with_default_address(bus.clone());
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert_eq!(dev.variant(), None);
    assert!(dev.tach_enabled());
    assert_eq!(dev.temp_source(), TempSource::External);
    dev.set_temp_source(TempSource::Internal);
    assert_eq!(dev.temp_source(), TempSource::Internal);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_detects_variants_and_rejects_bad_ids() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());

    assert_eq!(dev.probe(), Ok(Variant::Emc2101));
    assert_eq!(dev.variant(), Some(Variant::Emc2101));

    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::PRODUCT_ID),
        &[PRODUCT_ID_EMC2101_R],
    );
    assert_eq!(dev.probe(), Ok(Variant::Emc2101R));
    assert_eq!(dev.variant(), Some(Variant::Emc2101R));

    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::PRODUCT_ID), &[0x99]);
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));

    let _ = bus
        .clone()
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::PRODUCT_ID),
            &[PRODUCT_ID_EMC2101],
        )
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::MANUFACTURER_ID), &[0x00]);
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
}

#[test]
fn init_configures_alt_tach_polarity_and_prog_mode() {
    // Tach enabled + inverted PWM.
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let cfg = SensorConfig::new()
        .with_enable_tach(true)
        .with_invert_pwm(true);
    let mut dev = Emc2101::new(bus.clone(), cfg).unwrap();

    assert_eq!(dev.init(), Ok(Variant::Emc2101));
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG)),
        reg::CFG_ALT_TACH
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
        reg::FAN_CFG_PROG | reg::FAN_CFG_POLARITY
    );

    // Tach disabled + normal PWM polarity.
    let bus2 = mock_emc2101(DEFAULT_ADDRESS);
    let _ = bus2.clone().with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::PRODUCT_ID),
        &[PRODUCT_ID_EMC2101_R],
    );
    let cfg2 = SensorConfig::new()
        .with_enable_tach(false)
        .with_invert_pwm(false);
    let mut dev2 = Emc2101::new(bus2.clone(), cfg2).unwrap();

    assert_eq!(dev2.init(), Ok(Variant::Emc2101R));
    assert_eq!(bus2.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG)), 0x00);
    assert_eq!(
        bus2.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
        reg::FAN_CFG_PROG
    );
}

#[test]
fn pwm_duty_step_permille_bounds_and_masking() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());

    // Invalid step / permille rejected without touching bus.
    bus.clear_log();
    assert_eq!(
        dev.set_duty_step(MAX_FAN_STEP + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_duty_permille(MAX_DUTY_PERMILLE + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    dev.set_duty_step(0).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_SETTING)),
        0
    );
    assert_eq!(dev.read_duty_step(), Ok(0));
    assert_eq!(dev.read_duty_permille(), Ok(0));

    dev.set_duty_permille(500).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_SETTING)),
        32
    );
    assert_eq!(dev.read_duty_step(), Ok(32));
    assert_eq!(dev.read_duty_permille(), Ok(508));

    dev.set_duty_permille(MAX_DUTY_PERMILLE).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_SETTING)),
        MAX_FAN_STEP
    );
    assert_eq!(dev.read_duty_step(), Ok(MAX_FAN_STEP));
    assert_eq!(dev.read_duty_permille(), Ok(MAX_DUTY_PERMILLE));

    // Upper reserved bits in FAN_SETTING are masked off on readback.
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::FAN_SETTING), &[0xC0 | 31]);
    assert_eq!(dev.read_duty_step(), Ok(31));
    assert_eq!(dev.read_duty_permille(), Ok(492));
}

#[test]
fn tach_read_order_rpm_stall_and_disabled_behavior() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());

    // Reading TACH_LO must precede TACH_HI to latch the high byte (DS20006053C).
    bus.clear_log();
    assert_eq!(dev.read_tach_raw(), Ok(2_700));
    let transfers = bus.transfers();
    assert_eq!(transfers.len(), 2);
    assert_eq!(transfers[0].ops[0], MockOp::Write(vec![reg::TACH_LO]));
    assert_eq!(transfers[1].ops[0], MockOp::Write(vec![reg::TACH_HI]));
    assert_eq!(dev.read_rpm(), Ok(Some(2_000)));

    // 1800 -> 3000 RPM (0x0708 = lo 0x08, hi 0x07).
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::TACH_LO), &[0x08, 0x07]);
    assert_eq!(dev.read_rpm(), Ok(Some(3_000)));

    // Stalled fan (0xFFFF -> 0 RPM).
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::TACH_LO), &[0xFF, 0xFF]);
    assert_eq!(dev.read_rpm(), Ok(Some(0)));

    // Tach disabled -> returns Ok(None) without touching the bus.
    let mut no_tach =
        Emc2101::new(bus.clone(), SensorConfig::new().with_enable_tach(false)).unwrap();
    bus.clear_log();
    assert_eq!(no_tach.read_rpm(), Ok(None));
    assert!(bus.transfers().is_empty());
}

#[test]
fn lut_validation_programming_and_prog_toggle() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let cfg = SensorConfig::new().with_invert_pwm(true);
    let mut dev = Emc2101::new(bus.clone(), cfg).unwrap();
    dev.init().unwrap();

    let valid_lut = [
        LutEntry::from_permille(30, 200).unwrap(),
        LutEntry::from_permille(40, 300).unwrap(),
        LutEntry::from_permille(50, 450).unwrap(),
        LutEntry::from_permille(60, 600).unwrap(),
        LutEntry::from_permille(70, 750).unwrap(),
        LutEntry::from_permille(80, 850).unwrap(),
        LutEntry::from_permille(90, 950).unwrap(),
        LutEntry::from_permille(100, 1_000).unwrap(),
    ];

    // Out-of-range temperature (>127) fails before touching bus.
    let mut bad_temp = valid_lut;
    bad_temp[5].temp_c = 128;
    bus.clear_log();
    assert_eq!(
        dev.write_lut(&bad_temp, 4, true),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Out-of-range duty step (>63) fails before touching bus.
    let mut bad_step = valid_lut;
    bad_step[7].duty_step = 64;
    assert_eq!(
        dev.write_lut(&bad_step, 4, true),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Program LUT without activating -> PROG stays 1, POLARITY preserved.
    dev.write_lut(&valid_lut, 5, false).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
        reg::FAN_CFG_PROG | reg::FAN_CFG_POLARITY
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LUT_HYSTERESIS)),
        5
    );
    for (i, entry) in valid_lut.iter().enumerate() {
        let base = u16::from(reg::LUT_BASE) + (i as u16) * 2;
        assert_eq!(bus.register(DEFAULT_ADDRESS, base), entry.temp_c);
        assert_eq!(bus.register(DEFAULT_ADDRESS, base + 1), entry.duty_step);
    }

    // Program LUT and activate -> sets PROG = 1 while writing, then clears PROG = 0 while preserving POLARITY.
    bus.clear_log();
    dev.write_lut(&valid_lut, 3, true).unwrap();
    let transfers = bus.transfers();
    // First write after reading FAN_CONFIG sets PROG = 1.
    assert_eq!(
        transfers[1].ops,
        vec![MockOp::Write(vec![
            reg::FAN_CONFIG,
            reg::FAN_CFG_PROG | reg::FAN_CFG_POLARITY,
        ])]
    );
    // Final write clears PROG = 0 while keeping POLARITY = 1.
    assert_eq!(
        transfers.last().unwrap().ops,
        vec![MockOp::Write(vec![reg::FAN_CONFIG, reg::FAN_CFG_POLARITY])]
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::FAN_CONFIG)),
        reg::FAN_CFG_POLARITY
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::LUT_HYSTERESIS)),
        3
    );
}

#[test]
fn temperature_readings_latch_order_contracts_and_error_recovery() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());

    // External diode latch order: EXT_TEMP_HI (0x01) before EXT_TEMP_LO (0x10).
    bus.clear_log();
    assert_eq!(dev.read_external_temp_mc(), Ok(25_125));
    let transfers = bus.transfers();
    assert_eq!(transfers.len(), 2);
    assert_eq!(transfers[0].ops[0], MockOp::Write(vec![reg::EXT_TEMP_HI]));
    assert_eq!(transfers[1].ops[0], MockOp::Write(vec![reg::EXT_TEMP_LO]));

    // Internal positive and negative temperatures.
    assert_eq!(dev.read_internal_temp_mc(), Ok(25_000));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::INT_TEMP), &[0xF6]); // -10 °C
    assert_eq!(dev.read_internal_temp_mc(), Ok(-10_000));

    // Negative external diode temperature: -12.375 °C -> -99 * 0.125 = (-13 << 3) | 5 -> hi = 0xF3, lo = 0xA0.
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::EXT_TEMP_HI), &[0xF3])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::EXT_TEMP_LO), &[0xA0]);
    assert_eq!(dev.read_external_temp_mc(), Ok(-12_375));

    // Status register read.
    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::STATUS),
        &[reg::STATUS_EXT_FAULT | reg::STATUS_TACH_LIMIT],
    );
    assert_eq!(
        dev.read_status(),
        Ok(reg::STATUS_EXT_FAULT | reg::STATUS_TACH_LIMIT)
    );

    // Polymorphic &mut dyn TempSensor (External, then Internal).
    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(-1_238));
        assert_eq!(sensor.read_temp_c_x10(), Ok(-124));
    }
    dev.set_temp_source(TempSource::Internal);
    {
        let sensor: &mut dyn TempSensor = &mut dev;
        assert_eq!(sensor.read_temp_c_x100(), Ok(-1_000));
        assert_eq!(sensor.read_temp_c_x10(), Ok(-100));
    }

    // Polymorphic &mut dyn FanControl.
    {
        let fan: &mut dyn FanControl = &mut dev;
        assert_eq!(fan.set_duty_permille(750), Ok(()));
        assert_eq!(fan.duty_permille(), Ok(746)); // step 47 -> 746 permille
        assert_eq!(fan.read_rpm(), Ok(Some(2_000)));
        assert_eq!(fan.set_duty_permille(1_001), Err(Status::INVALID_ARGUMENT));
    }

    // Transient bus errors propagate and recover cleanly.
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_external_temp_mc(), Err(Status::BUSY));
    assert_eq!(dev.read_external_temp_mc(), Ok(-12_375));

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.set_duty_permille(500), Err(Status::IO));
    assert_eq!(dev.set_duty_permille(500), Ok(()));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_emc2101(DEFAULT_ADDRESS);
    let mut dev = Emc2101::with_default_address(bus.clone());
    let lut = [
        LutEntry::from_permille(30, 200).unwrap(),
        LutEntry::from_permille(40, 300).unwrap(),
        LutEntry::from_permille(50, 400).unwrap(),
        LutEntry::from_permille(60, 500).unwrap(),
        LutEntry::from_permille(70, 650).unwrap(),
        LutEntry::from_permille(80, 800).unwrap(),
        LutEntry::from_permille(90, 900).unwrap(),
        LutEntry::from_permille(100, 1_000).unwrap(),
    ];

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.init().unwrap();
    dev.set_duty_permille(500).unwrap();
    dev.read_duty_permille().unwrap();
    dev.read_rpm().unwrap();
    dev.write_lut(&lut, 4, true).unwrap();
    dev.read_internal_temp_mc().unwrap();
    dev.read_external_temp_mc().unwrap();
    dev.read_status().unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.init().is_ok());
        assert!(dev.set_duty_step(32).is_ok());
        assert!(dev.read_duty_step().is_ok());
        assert!(dev.set_duty_permille(500).is_ok());
        assert!(dev.read_duty_permille().is_ok());
        assert!(dev.read_tach_raw().is_ok());
        assert!(dev.read_rpm().is_ok());
        assert!(dev.write_lut(&lut, 4, true).is_ok());
        assert!(dev.read_internal_temp_mc().is_ok());
        assert!(dev.read_external_temp_mc().is_ok());
        assert!(dev.read_status().is_ok());
        {
            let fan: &mut dyn FanControl = &mut dev;
            assert!(fan.set_duty_permille(750).is_ok());
            assert!(fan.duty_permille().is_ok());
            assert!(fan.read_rpm().is_ok());
        }
        {
            let sensor: &mut dyn TempSensor = &mut dev;
            assert!(sensor.read_temp_c_x100().is_ok());
            assert!(sensor.read_temp_c_x10().is_ok());
        }
    });
    assert_eq!(allocs, 0);
}
