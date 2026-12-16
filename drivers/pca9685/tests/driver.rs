use lemnos_driver_pca9685::{
    ADDR_MAX, ADDR_MIN, BacklightControl, CHANNEL_COUNT, DEFAULT_ADDRESS, DEFAULT_OSC_HZ,
    DriverConfig, MAX_DUTY_U12, MAX_PRESCALE, MIN_PRESCALE, OutputDrive, Pca9685, Status,
    actual_freq_hz, duty_u8_to_u12, prescale_for_freq_hz, pulse_us_to_ticks, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_pca(address: u8) -> MockI2c {
    // Power-on default MODE1 = SLEEP | ALLCALL (0x11) per NXP PCA9685 Datasheet Rev. 4 Table 5.
    MockI2c::new()
        .with_target(address, AddressWidth::Bits8)
        .with_registers(
            address,
            u16::from(reg::MODE1),
            &[reg::MODE1_SLEEP | reg::MODE1_ALLCALL],
        )
}

fn read_channel_regs(bus: &MockI2c, address: u8, ch: u8) -> [u8; 4] {
    let base = u16::from(reg::channel_base_reg(ch));
    [
        bus.register(address, base),
        bus.register(address, base + 1),
        bus.register(address, base + 2),
        bus.register(address, base + 3),
    ]
}

#[test]
fn address_and_osc_hz_validation_and_accessors() {
    let bus = mock_pca(DEFAULT_ADDRESS);
    assert_eq!(
        Pca9685::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pca9685::new(bus.clone(), ADDR_MIN - 1).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pca9685::new(bus.clone(), ADDR_MAX + 1).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pca9685::new(bus.clone(), 0xFF).unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let dev_min = Pca9685::new(bus.clone(), ADDR_MIN).unwrap();
    assert_eq!(dev_min.address(), ADDR_MIN);
    assert_eq!(dev_min.osc_hz(), DEFAULT_OSC_HZ);
    assert_eq!(dev_min.prescale(), 30);

    let dev_max = Pca9685::new(bus.clone(), ADDR_MAX).unwrap();
    assert_eq!(dev_max.address(), ADDR_MAX);

    assert_eq!(
        Pca9685::with_default_address(bus.clone())
            .with_osc_hz(0)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pca9685::with_default_address(bus.clone())
            .with_osc_hz(999_999)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Pca9685::with_default_address(bus.clone())
            .with_osc_hz(50_000_001)
            .unwrap_err(),
        Status::INVALID_ARGUMENT
    );

    let mut dev = Pca9685::with_default_address(bus.clone())
        .with_osc_hz(24_000_000)
        .unwrap();
    assert_eq!(dev.osc_hz(), 24_000_000);
    assert_eq!(dev.bus().transfers().len(), 0);
    assert_eq!(dev.bus_mut().transfers().len(), 0);
    let returned_bus = dev.release();
    assert_eq!(returned_bus.transfers().len(), 0);
}

#[test]
fn prescaler_freq_servo_and_duty_math() {
    assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 200), Ok(30));
    assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 50), Ok(121));
    assert_eq!(prescale_for_freq_hz(DEFAULT_OSC_HZ, 1526), Ok(MIN_PRESCALE));
    assert_eq!(prescale_for_freq_hz(50_000_000, 100), Ok(121));

    assert_eq!(prescale_for_freq_hz(0, 50), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        prescale_for_freq_hz(DEFAULT_OSC_HZ, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        prescale_for_freq_hz(DEFAULT_OSC_HZ, 5_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        prescale_for_freq_hz(DEFAULT_OSC_HZ, 10),
        Err(Status::INVALID_ARGUMENT)
    );

    assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, 30), 197);
    assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, 121), 50);
    assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, MIN_PRESCALE), 1526);
    assert_eq!(actual_freq_hz(DEFAULT_OSC_HZ, MAX_PRESCALE), 24);
    assert_eq!(actual_freq_hz(0, 30), 0);

    // 50 Hz servo pulses (prescale 121 @ 25 MHz)
    assert_eq!(pulse_us_to_ticks(0, DEFAULT_OSC_HZ, 121), Ok(0));
    assert_eq!(pulse_us_to_ticks(500, DEFAULT_OSC_HZ, 121), Ok(102));
    assert_eq!(pulse_us_to_ticks(1000, DEFAULT_OSC_HZ, 121), Ok(205));
    assert_eq!(pulse_us_to_ticks(1500, DEFAULT_OSC_HZ, 121), Ok(307));
    assert_eq!(pulse_us_to_ticks(2000, DEFAULT_OSC_HZ, 121), Ok(410));
    assert_eq!(pulse_us_to_ticks(2500, DEFAULT_OSC_HZ, 121), Ok(512));

    assert_eq!(
        pulse_us_to_ticks(25_000, DEFAULT_OSC_HZ, 121),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        pulse_us_to_ticks(u32::MAX, DEFAULT_OSC_HZ, 121),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        pulse_us_to_ticks(1500, 0, 121),
        Err(Status::INVALID_ARGUMENT)
    );

    assert_eq!(duty_u8_to_u12(0), 0);
    assert_eq!(duty_u8_to_u12(128), 2056);
    assert_eq!(duty_u8_to_u12(255), MAX_DUTY_U12);
}

#[test]
fn init_sleep_wake_and_prescale_follow_nxp_sequence() {
    let bus = mock_pca(DEFAULT_ADDRESS);
    let mut dev = Pca9685::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Invalid init config must not touch the bus.
    let bad_osc = DriverConfig {
        osc_hz: 0,
        ..DriverConfig::default()
    };
    assert_eq!(dev.init(bad_osc, &mut delay), Err(Status::INVALID_ARGUMENT));
    let bad_high_osc = DriverConfig {
        osc_hz: 50_000_001,
        ..DriverConfig::default()
    };
    assert_eq!(
        dev.init(bad_high_osc, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    let bad_freq = DriverConfig {
        freq_hz: 5_000,
        ..DriverConfig::default()
    };
    assert_eq!(
        dev.init(bad_freq, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());
    assert_eq!(delay.calls, 0);

    // Valid init: 50 Hz servo config, OpenDrain + inverted outputs.
    let cfg = DriverConfig {
        freq_hz: 50,
        osc_hz: DEFAULT_OSC_HZ,
        output_drive: OutputDrive::OpenDrain,
        invert_outputs: true,
    };
    dev.init(cfg, &mut delay).unwrap();
    assert_eq!(dev.prescale(), 121);
    assert_eq!(dev.osc_hz(), DEFAULT_OSC_HZ);
    assert_eq!(delay.calls, 1);
    assert_eq!(delay.total_ns, 500_000);

    // Check exact I2C transfer sequence:
    // 1. Write MODE2 = INVRT (0x10), OUTDRV=0
    // 2. Read MODE1 (0x11 = SLEEP | ALLCALL)
    // 3. Write MODE1 = AI | SLEEP | ALLCALL (0x31)
    // 4. Write PRE_SCALE = 121
    // 5. Write MODE1 = AI | ALLCALL (0x21)
    //    (500 us delay)
    // 6. Write MODE1 = RESTART | AI | ALLCALL (0xA1)
    let xfers = bus.transfers();
    assert_eq!(xfers.len(), 6);
    assert_eq!(
        xfers[0].ops,
        vec![MockOp::Write(vec![reg::MODE2, reg::MODE2_INVRT])]
    );
    assert_eq!(
        xfers[1].ops,
        vec![MockOp::Write(vec![reg::MODE1]), MockOp::Read(1)]
    );
    assert_eq!(
        xfers[2].ops,
        vec![MockOp::Write(vec![
            reg::MODE1,
            reg::MODE1_AI | reg::MODE1_SLEEP | reg::MODE1_ALLCALL
        ])]
    );
    assert_eq!(xfers[3].ops, vec![MockOp::Write(vec![reg::PRE_SCALE, 121])]);
    assert_eq!(
        xfers[4].ops,
        vec![MockOp::Write(vec![
            reg::MODE1,
            reg::MODE1_AI | reg::MODE1_ALLCALL
        ])]
    );
    assert_eq!(
        xfers[5].ops,
        vec![MockOp::Write(vec![
            reg::MODE1,
            reg::MODE1_RESTART | reg::MODE1_AI | reg::MODE1_ALLCALL
        ])]
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::PRE_SCALE)),
        121
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE2)),
        reg::MODE2_INVRT
    );

    // Default config sets MODE2 = OUTDRV (0x04) and PRE_SCALE = 30.
    bus.clear_log();
    dev.init(DriverConfig::default(), &mut delay).unwrap();
    assert_eq!(dev.prescale(), 30);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE2)),
        reg::MODE2_OUTDRV
    );
    assert_eq!(delay.total_ns, 1_000_000);

    // Invalid prescale (< 3) must not touch the bus.
    bus.clear_log();
    assert_eq!(
        dev.set_prescale(2, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_pwm_freq_hz(0, &mut delay),
        Err(Status::INVALID_ARGUMENT)
    );
    assert!(bus.transfers().is_empty());

    // Sleep and wake sequence.
    bus.clear_log();
    dev.sleep().unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE1)),
        reg::MODE1_AI | reg::MODE1_SLEEP | reg::MODE1_ALLCALL
    );
    assert_eq!(delay.total_ns, 1_000_000);

    dev.wake(&mut delay).unwrap();
    assert_eq!(delay.total_ns, 1_500_000);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::MODE1)),
        reg::MODE1_RESTART | reg::MODE1_AI | reg::MODE1_ALLCALL
    );
}

#[test]
fn channel_writes_servo_all_off_and_validation() {
    let bus = mock_pca(0x41);
    let mut dev = Pca9685::new(bus.clone(), 0x41).unwrap();
    let mut delay = MockDelay::new();
    dev.init(
        DriverConfig {
            freq_hz: 50,
            ..DriverConfig::default()
        },
        &mut delay,
    )
    .unwrap();
    bus.clear_log();

    // Raw 12-bit ON/OFF write on channel 0.
    dev.set_channel_raw(0, 0x0123, 0x0ABC).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 0), [0x23, 0x01, 0xBC, 0x0A]);

    // Full ON and full OFF on channel 15 (base reg 0x42).
    dev.set_channel_full_on(15).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 15), [0x00, 0x10, 0x00, 0x00]);
    dev.set_channel_full_off(15).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 15), [0x00, 0x00, 0x00, 0x10]);

    // 12-bit duty: 0 -> full off, 4095 -> full on, mid -> on=0, off=duty.
    dev.set_channel_duty_u12(2, 0).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 2), [0x00, 0x00, 0x00, 0x10]);
    dev.set_channel_duty_u12(2, MAX_DUTY_U12).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 2), [0x00, 0x10, 0x00, 0x00]);
    dev.set_channel_duty_u12(2, 1024).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 2), [0x00, 0x00, 0x00, 0x04]);

    // 8-bit duty.
    dev.set_channel_duty_u8(3, 0).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 3), [0x00, 0x00, 0x00, 0x10]);
    dev.set_channel_duty_u8(3, 128).unwrap();
    // 2056 = 0x0808
    assert_eq!(read_channel_regs(&bus, 0x41, 3), [0x00, 0x00, 0x08, 0x08]);
    dev.set_channel_duty_u8(3, 255).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 3), [0x00, 0x10, 0x00, 0x00]);

    // Servo pulse width: 1500 us @ 50 Hz (prescale 121) -> 307 ticks (0x0133).
    dev.set_channel_servo_us(4, 1500).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 4), [0x00, 0x00, 0x33, 0x01]);
    dev.set_channel_servo_us(4, 0).unwrap();
    assert_eq!(read_channel_regs(&bus, 0x41, 4), [0x00, 0x00, 0x00, 0x10]);

    // all_off: single 5-byte write [ALL_LED_ON_L, 0, 0, 0, 0x10].
    bus.clear_log();
    dev.all_off().unwrap();
    let xfers = bus.transfers();
    assert_eq!(xfers.len(), 1);
    assert_eq!(
        xfers[0].ops,
        vec![MockOp::Write(vec![
            reg::ALL_LED_ON_L,
            0x00,
            0x00,
            0x00,
            0x10
        ])]
    );

    // Invalid channels, duties, and pulses must NOT touch the bus.
    bus.clear_log();
    assert_eq!(
        dev.set_channel_raw(CHANNEL_COUNT, 0, 100),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_raw(0, 4096, 0),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_raw(0, 0, 4096),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(dev.set_channel_full_on(16), Err(Status::INVALID_ARGUMENT));
    assert_eq!(dev.set_channel_full_off(16), Err(Status::INVALID_ARGUMENT));
    assert_eq!(
        dev.set_channel_duty_u12(16, 100),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_duty_u12(0, 4096),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_duty_u8(16, 128),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_servo_us(16, 1500),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.set_channel_servo_us(0, 25_000),
        Err(Status::INVALID_ARGUMENT)
    );
    assert_eq!(
        dev.backlight_channel(16).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(bus.transfers().is_empty());
}

#[test]
fn polymorphic_backlight_normal_inverted_and_bus_errors() {
    let bus = mock_pca(DEFAULT_ADDRESS);
    let mut dev = Pca9685::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(DriverConfig::default(), &mut delay).unwrap();

    // Non-inverted polymorphic BacklightControl on channel 5.
    {
        let mut bl = dev.backlight_channel(5).unwrap();
        assert_eq!(bl.channel(), 5);
        assert!(!bl.is_inverted());
        let dyn_bl: &mut dyn BacklightControl = &mut bl;
        assert_eq!(dyn_bl.max_brightness(), 255);
        dyn_bl.set_brightness(0).unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 5),
            [0x00, 0x00, 0x00, 0x10]
        );
        dyn_bl.set_brightness(128).unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 5),
            [0x00, 0x00, 0x08, 0x08]
        );
        dyn_bl.set_brightness(255).unwrap();
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 5),
            [0x00, 0x10, 0x00, 0x00]
        );
    }

    // Inverted polymorphic BacklightControl on channel 6.
    {
        let mut bl = dev.backlight_channel(6).unwrap().with_inverted(true);
        assert_eq!(bl.channel(), 6);
        assert!(bl.is_inverted());
        let dyn_bl: &mut dyn BacklightControl = &mut bl;
        dyn_bl.set_brightness(0).unwrap();
        // Inverted 0 -> 255 -> full ON
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 6),
            [0x00, 0x10, 0x00, 0x00]
        );
        dyn_bl.set_brightness(255).unwrap();
        // Inverted 255 -> 0 -> full OFF
        assert_eq!(
            read_channel_regs(&bus, DEFAULT_ADDRESS, 6),
            [0x00, 0x00, 0x00, 0x10]
        );
    }

    // Bus error propagation and recovery.
    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.set_channel_duty_u12(0, 500), Err(Status::BUSY));
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.all_off(), Err(Status::IO));
    bus.fail_next(ErrorKind::Busy);
    {
        let mut bl = dev.backlight_channel(5).unwrap();
        assert_eq!(bl.set_brightness(100), Err(Status::BUSY));
    }
    // Subsequent call succeeds cleanly.
    dev.all_off().unwrap();
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = mock_pca(DEFAULT_ADDRESS);
    let mut dev = Pca9685::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Warm up MockI2c's register BTreeMap entries before counting allocations.
    dev.init(
        DriverConfig {
            freq_hz: 50,
            ..DriverConfig::default()
        },
        &mut delay,
    )
    .unwrap();
    dev.set_channel_raw(0, 10, 200).unwrap();
    dev.set_channel_duty_u12(1, 2048).unwrap();
    dev.set_channel_servo_us(2, 1500).unwrap();
    dev.backlight_channel(3)
        .unwrap()
        .set_brightness(128)
        .unwrap();
    dev.all_off().unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        dev.set_pwm_freq_hz(50, &mut delay).unwrap();
        dev.set_channel_raw(0, 0, 1000).unwrap();
        dev.set_channel_full_on(0).unwrap();
        dev.set_channel_full_off(0).unwrap();
        dev.set_channel_duty_u12(1, 0).unwrap();
        dev.set_channel_duty_u12(1, 2048).unwrap();
        dev.set_channel_duty_u12(1, MAX_DUTY_U12).unwrap();
        dev.set_channel_duty_u8(1, 180).unwrap();
        dev.set_channel_servo_us(2, 1500).unwrap();
        dev.sleep().unwrap();
        dev.wake(&mut delay).unwrap();
        {
            let mut bl = dev.backlight_channel(3).unwrap().with_inverted(true);
            let dyn_bl: &mut dyn BacklightControl = &mut bl;
            dyn_bl.set_brightness(64).unwrap();
            dyn_bl.set_brightness(255).unwrap();
        }
        dev.all_off().unwrap();
    });
    assert_eq!(allocs, 0);
}
