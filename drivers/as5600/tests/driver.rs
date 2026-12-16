use lemnos_driver_as5600::{
    As5600, Config, DEFAULT_ADDRESS, Diagnostics, FastFilterThreshold, Hysteresis, MAX_RAW,
    MagnetStatus, OutputStage, PowerMode, PwmFrequency, RotaryEncoder, SlowFilter, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_as5600(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::ZMCO), &[0x00])
        .with_registers(addr, u16::from(reg::ZPOS_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::MPOS_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::MANG_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::CONF_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::STATUS), &[reg::STATUS_MD])
        .with_registers(addr, u16::from(reg::RAW_ANGLE_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::ANGLE_HI), &[0x00, 0x00])
        .with_registers(addr, u16::from(reg::AGC), &[0x40])
        .with_registers(addr, u16::from(reg::MAGNITUDE_HI), &[0x08, 0x00])
}

#[test]
fn address_validation_constructors_and_accessors() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            As5600::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = As5600::new(bus.clone(), 0x08).unwrap();
    assert_eq!(dev_min.address(), 0x08);

    let dev_max = As5600::new(bus.clone(), 0x77).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = As5600::with_default_address(bus.clone());
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn status_decoding_and_diagnostics_readback() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());

    let status = dev.read_status().unwrap();
    assert!(status.magnet_detected());
    assert!(!status.magnet_too_weak());
    assert!(!status.magnet_too_strong());
    assert!(status.is_in_range());

    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::STATUS),
        &[reg::STATUS_MD | reg::STATUS_ML],
    );
    let weak = dev.read_status().unwrap();
    assert!(weak.magnet_detected());
    assert!(weak.magnet_too_weak());
    assert!(!weak.magnet_too_strong());
    assert!(!weak.is_in_range());

    let _ = bus.clone().with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::STATUS),
        &[reg::STATUS_MD | reg::STATUS_MH],
    );
    let strong = dev.read_status().unwrap();
    assert!(strong.magnet_detected());
    assert!(!strong.magnet_too_weak());
    assert!(strong.magnet_too_strong());
    assert!(!strong.is_in_range());

    // AGC + 12-bit masked MAGNITUDE + combined Diagnostics snapshot.
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[reg::STATUS_MD])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::AGC), &[0x7F])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::MAGNITUDE_HI), &[0xFA, 0xBC]);

    assert_eq!(dev.read_agc(), Ok(0x7F));
    assert_eq!(dev.read_magnitude(), Ok(0x0ABC));
    assert_eq!(
        dev.read_diagnostics(),
        Ok(Diagnostics {
            status: MagnetStatus(reg::STATUS_MD),
            agc: 0x7F,
            magnitude: 0x0ABC,
        })
    );
}

#[test]
fn angle_masking_cdeg_scaling_and_polymorphic_contract() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());

    let cases: &[(u16, u16)] = &[
        (0, 0),
        (1024, 9_000),
        (2048, 18_000),
        (3072, 27_000),
        (4095, 35_991),
    ];

    for &(raw, expected_cdeg) in cases {
        // Set upper reserved bits (0xF000) to verify 12-bit masking on both registers.
        let raw_bytes = (raw | 0xF000).to_be_bytes();
        let _ = bus
            .clone()
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::RAW_ANGLE_HI), &raw_bytes)
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::ANGLE_HI), &raw_bytes);

        assert_eq!(dev.read_raw_angle(), Ok(raw));
        assert_eq!(dev.read_angle(), Ok(raw));
        assert_eq!(dev.read_raw_angle_cdeg(), Ok(expected_cdeg));
        assert_eq!(dev.read_angle_cdeg(), Ok(expected_cdeg));

        // Polymorphic dispatch via &mut dyn RotaryEncoder.
        let enc: &mut dyn RotaryEncoder = &mut dev;
        assert_eq!(enc.max_raw(), MAX_RAW);
        assert_eq!(enc.raw_angle(), Ok(raw));
        assert_eq!(enc.angle_cdeg(), Ok(expected_cdeg));
    }
}

#[test]
fn config_round_trip_range_registers_and_burn_count() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());

    // Config write and readback round-trip.
    let cfg = Config::new()
        .with_power_mode(PowerMode::Lpm2)
        .with_hysteresis(Hysteresis::Lsb3)
        .with_output_stage(OutputStage::DigitalPwm)
        .with_pwm_frequency(PwmFrequency::Hz460)
        .with_slow_filter(SlowFilter::X4)
        .with_fast_filter(FastFilterThreshold::Lsb18)
        .with_watchdog(true);

    dev.write_config(cfg).unwrap();
    let [hi, lo] = cfg.encode().to_be_bytes();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CONF_HI)), hi);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CONF_LO)), lo);
    assert_eq!(dev.read_config(), Ok(cfg));

    // Out-of-range ZPOS / MPOS / MANG (> 4095) fail without touching the bus.
    bus.clear_log();
    assert_eq!(
        dev.set_zero_position(MAX_RAW + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_max_position(MAX_RAW + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_max_angle(u16::MAX), Err(Status::INVALID_ARGUMENT));
    assert!(bus.transfers().is_empty());

    // Valid ZPOS / MPOS / MANG writes.
    dev.set_zero_position(0x0123).unwrap();
    assert_eq!(
        bus.transfers().last().unwrap().ops,
        vec![MockOp::Write(vec![reg::ZPOS_HI, 0x01, 0x23])]
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ZPOS_HI)), 0x01);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ZPOS_LO)), 0x23);

    dev.set_max_position(0x0ABC).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MPOS_HI)), 0x0A);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MPOS_LO)), 0xBC);

    dev.set_max_angle(MAX_RAW).unwrap();
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MANG_HI)), 0x0F);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MANG_LO)), 0xFF);

    // ZMCO burn count masks upper reserved bits (bits 7..=2).
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::ZMCO), &[0xFE]);
    assert_eq!(dev.read_burn_count(), Ok(2));
}

#[test]
fn propagates_i2c_errors_and_recovers() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::ANGLE_HI), &[0x08, 0x00]);
    let mut dev = As5600::with_default_address(bus.clone());

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_angle(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_diagnostics(), Err(Status::IO));

    bus.fail_next(ErrorKind::Failed);
    assert_eq!(dev.write_config(Config::default()), Err(Status::IO));

    // Subsequent transfers recover cleanly.
    assert_eq!(dev.read_angle(), Ok(2048));
    assert_eq!(dev.read_angle_cdeg(), Ok(18_000));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_as5600(DEFAULT_ADDRESS);
    let mut dev = As5600::with_default_address(bus.clone());
    let cfg = Config::new()
        .with_power_mode(PowerMode::Normal)
        .with_slow_filter(SlowFilter::X8);

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.read_status().unwrap();
    dev.read_raw_angle().unwrap();
    dev.read_angle().unwrap();
    dev.read_angle_cdeg().unwrap();
    dev.read_raw_angle_cdeg().unwrap();
    dev.read_agc().unwrap();
    dev.read_magnitude().unwrap();
    dev.read_diagnostics().unwrap();
    dev.read_burn_count().unwrap();
    dev.write_config(cfg).unwrap();
    dev.read_config().unwrap();
    dev.set_zero_position(100).unwrap();
    dev.set_max_position(3000).unwrap();
    dev.set_max_angle(4095).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.read_status().is_ok());
        assert!(dev.read_raw_angle().is_ok());
        assert!(dev.read_angle().is_ok());
        assert!(dev.read_angle_cdeg().is_ok());
        assert!(dev.read_raw_angle_cdeg().is_ok());
        assert!(dev.read_agc().is_ok());
        assert!(dev.read_magnitude().is_ok());
        assert!(dev.read_diagnostics().is_ok());
        assert!(dev.read_burn_count().is_ok());
        assert!(dev.write_config(cfg).is_ok());
        assert_eq!(dev.read_config(), Ok(cfg));
        assert!(dev.set_zero_position(100).is_ok());
        assert!(dev.set_max_position(3000).is_ok());
        assert!(dev.set_max_angle(4095).is_ok());
        {
            let enc: &mut dyn RotaryEncoder = &mut dev;
            assert!(enc.raw_angle().is_ok());
            assert!(enc.angle_cdeg().is_ok());
        }
    });
    assert_eq!(allocs, 0);
}
