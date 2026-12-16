use lemnos_driver_dw9807::{
    DEFAULT_ADDRESS, Dw9807, FocusActuator, MAX_POSITION, Prescale, RingingConfig, SacMode, Status,
    reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_dw9807(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(
            addr,
            u16::from(reg::CTL),
            &[0x00, 0x00, 0x00, 0x00, 0x01, 0x20],
        )
}

#[test]
fn address_validation_constructors_and_accessors() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Dw9807::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Dw9807::new(bus.clone(), 0x08).unwrap();
    assert_eq!(dev_min.address(), 0x08);
    assert_eq!(dev_min.position(), 0);
    assert!(!dev_min.is_powered_down());

    let dev_max = Dw9807::new(bus.clone(), 0x77).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = Dw9807::with_default_address(bus.clone());
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert_eq!(dev.position(), 0);
    assert!(!dev.is_powered_down());
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn init_ringing_config_and_power_down_preserve_ring_flag() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());

    // Invalid sact (> 63) is rejected before touching the bus, whether enabled or disabled.
    assert_eq!(
        dev.init(RingingConfig {
            enable: true,
            sact: 64,
            ..RingingConfig::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.init(RingingConfig {
            enable: false,
            sact: 255,
            ..RingingConfig::default()
        }),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Direct mode init wakes actuator and parks at position 0.
    dev.init(RingingConfig::disabled()).unwrap();
    assert!(!dev.is_powered_down());
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)), 0x00);
    assert_eq!(dev.read_position(), Ok(0));

    // Move to 300, then re-init with ringing enabled; cached position is preserved.
    dev.set_position(300).unwrap();
    let cfg = RingingConfig {
        enable: true,
        sac_mode: SacMode::Sac3,
        prescale: Prescale::Div1x,
        sact: 0x1F,
    };
    dev.init(cfg).unwrap();
    assert!(!dev.is_powered_down());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
        reg::CTL_RING_EN
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE)),
        cfg.encode_mode()
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESONANCE)),
        0x1F
    );
    assert_eq!(dev.position(), 300);
    assert_eq!(dev.read_position(), Ok(300));

    // Power-down preserves CTL_RING_EN; waking clears only CTL_POWER_DOWN.
    dev.set_power_down(true).unwrap();
    assert!(dev.is_powered_down());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
        reg::CTL_POWER_DOWN | reg::CTL_RING_EN
    );

    dev.set_power_down(false).unwrap();
    assert!(!dev.is_powered_down());
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
        reg::CTL_RING_EN
    );

    // Disabling ringing on re-init clears RING_EN in subsequent power-down writes.
    dev.init(RingingConfig::disabled()).unwrap();
    dev.set_power_down(true).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTL)),
        reg::CTL_POWER_DOWN
    );
}

#[test]
fn position_burst_write_readback_busy_and_polymorphic_contract() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());

    // Out-of-range positions fail before touching the bus.
    assert_eq!(
        dev.set_position(MAX_POSITION + 1),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_position(u16::MAX), Err(Status::INVALID_ARGUMENT));
    assert!(bus.transfers().is_empty());
    assert_eq!(dev.position(), 0);

    // Valid position writes a single 3-byte burst [MSB, hi, lo].
    dev.set_position(0x02A5).unwrap();
    assert_eq!(dev.position(), 0x02A5);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::MSB)), 0x02);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::LSB)), 0xA5);
    assert_eq!(
        bus.transfers().last().unwrap().ops,
        vec![MockOp::Write(vec![reg::MSB, 0x02, 0xA5])]
    );
    assert_eq!(dev.read_position(), Ok(0x02A5));

    // Readback masks reserved upper bits in MSB.
    let bus_masked =
        bus.clone()
            .with_registers(DEFAULT_ADDRESS, u16::from(reg::MSB), &[0xFD, 0x34]);
    let _ = bus_masked;
    assert_eq!(dev.read_position(), Ok(0x0134));

    // Busy flag checks STATUS bit 0 only.
    assert_eq!(dev.is_busy(), Ok(false));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0xFE]);
    assert_eq!(dev.is_busy(), Ok(false));
    let _ = bus
        .clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0x01]);
    assert_eq!(dev.is_busy(), Ok(true));

    // Polymorphic dispatch via &mut dyn FocusActuator.
    {
        let actuator: &mut dyn FocusActuator = &mut dev;
        assert_eq!(actuator.max_position(), MAX_POSITION);
        assert_eq!(actuator.set_position(128), Ok(()));
        assert_eq!(actuator.position(), 128);
        assert_eq!(actuator.set_ratio_u16(0), Ok(()));
        assert_eq!(actuator.position(), 0);
        assert_eq!(actuator.set_ratio_u16(32_768), Ok(()));
        assert_eq!(actuator.position(), 512);
        assert_eq!(actuator.set_ratio_u16(u16::MAX), Ok(()));
        assert_eq!(actuator.position(), MAX_POSITION);
        assert_eq!(
            actuator.set_position(MAX_POSITION + 1),
            Err(Status::INVALID_ARGUMENT)
        );
        assert_eq!(actuator.position(), MAX_POSITION);
    }
    assert_eq!(dev.read_position(), Ok(MAX_POSITION));
}

#[test]
fn ramp_to_position_up_down_noop_and_error_guards() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Invalid target or zero step rejected before touching bus or delay.
    assert_eq!(
        dev.ramp_to_position(MAX_POSITION + 1, 10, 1_000, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.ramp_to_position(100, 0, 1_000, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());
    assert_eq!(delay.calls, 0);

    // Already at target: no bus traffic and no delay.
    dev.ramp_to_position(0, 10, 1_000, &mut delay).unwrap();
    assert!(bus.transfers().is_empty());
    assert_eq!(delay.calls, 0);

    // Ramp up: 0 -> 100 -> 200 -> 250 (3 writes, 2 inter-step delays).
    dev.ramp_to_position(250, 100, 1_000, &mut delay).unwrap();
    assert_eq!(dev.position(), 250);
    assert_eq!(dev.read_position(), Ok(250));
    assert_eq!(delay.calls, 2);
    assert_eq!(delay.total_ns, 2_000_000);
    let writes: Vec<Vec<u8>> = bus
        .target(DEFAULT_ADDRESS)
        .unwrap()
        .raw_writes
        .into_iter()
        .filter(|w| w.len() == 3)
        .collect();
    assert_eq!(
        writes,
        vec![
            vec![reg::MSB, 0x00, 100],
            vec![reg::MSB, 0x00, 200],
            vec![reg::MSB, 0x00, 250],
        ]
    );

    // Ramp down: 250 -> 170 -> 90 -> 50 (3 writes, 2 inter-step delays).
    bus.clear_log();
    delay = MockDelay::new();
    dev.ramp_to_position(50, 80, 500, &mut delay).unwrap();
    assert_eq!(dev.position(), 50);
    assert_eq!(delay.calls, 2);
    assert_eq!(delay.total_ns, 1_000_000);
    let down_writes = bus.target(DEFAULT_ADDRESS).unwrap().raw_writes;
    assert_eq!(
        down_writes,
        vec![
            vec![reg::MSB, 0x00, 170],
            vec![reg::MSB, 0x00, 90],
            vec![reg::MSB, 0x00, 50],
        ]
    );

    // Single large step reaches target with zero inter-step delays and no overflow.
    delay = MockDelay::new();
    dev.ramp_to_position(MAX_POSITION, u16::MAX, 1_000, &mut delay)
        .unwrap();
    assert_eq!(dev.position(), MAX_POSITION);
    assert_eq!(delay.calls, 0);

    // Mid-ramp I2C failure stops immediately and keeps last committed position.
    dev.set_position(0).unwrap();
    delay = MockDelay::new();
    // Allow first step (100), fail second step (200).
    dev.set_position(100).unwrap();
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(
        dev.ramp_to_position(300, 100, 1_000, &mut delay),
        Err(Status::IO)
    );
    assert_eq!(dev.position(), 100);
    assert_eq!(delay.calls, 0);
}

#[test]
fn propagates_i2c_errors_and_recovers() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());

    dev.set_position(200).unwrap();

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.set_position(400), Err(Status::IO));
    assert_eq!(dev.position(), 200);

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_position(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Failed);
    assert_eq!(dev.is_busy(), Err(Status::IO));

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.set_power_down(true), Err(Status::IO));
    assert!(!dev.is_powered_down());

    // Subsequent calls recover cleanly.
    assert_eq!(dev.set_position(400), Ok(()));
    assert_eq!(dev.read_position(), Ok(400));
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_dw9807(DEFAULT_ADDRESS);
    let mut dev = Dw9807::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    let cfg = RingingConfig {
        enable: true,
        sac_mode: SacMode::Sac3,
        prescale: Prescale::Div1x,
        sact: 0x20,
    };

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.init(cfg).unwrap();
    dev.set_position(100).unwrap();
    dev.read_position().unwrap();
    dev.is_busy().unwrap();
    dev.set_power_down(true).unwrap();
    dev.set_power_down(false).unwrap();
    dev.ramp_to_position(200, 50, 200, &mut delay).unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.init(cfg).is_ok());
        assert!(dev.set_position(120).is_ok());
        assert_eq!(dev.read_position(), Ok(120));
        assert_eq!(dev.is_busy(), Ok(false));
        assert!(dev.set_power_down(true).is_ok());
        assert!(dev.set_power_down(false).is_ok());
        assert!(dev.ramp_to_position(240, 60, 250, &mut delay).is_ok());
        {
            let actuator: &mut dyn FocusActuator = &mut dev;
            assert!(actuator.set_position(500).is_ok());
            assert!(actuator.set_ratio_u16(32_768).is_ok());
        }
    });
    assert_eq!(allocs, 0);
}
