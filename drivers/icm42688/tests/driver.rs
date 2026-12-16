use lemnos_driver_icm42688::{
    ADDR_HIGH, ADDR_LOW, AccelRange, DEFAULT_ADDRESS, GyroRange, Icm42688, Imu6Dof, ImuConfig,
    ImuFixedSample, Odr, RawSample, Status, TempSensor, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_icm42688(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::WHO_AM_I), &[WHO_AM_I_VALUE])
        .with_registers(addr, u16::from(reg::REG_BANK_SEL), &[0x03])
        .with_registers(addr, u16::from(reg::INT_STATUS), &[0x08])
        .with_registers(addr, u16::from(reg::DEVICE_CONFIG), &[0x00])
        .with_registers(addr, u16::from(reg::PWR_MGMT0), &[0x00])
        .with_registers(addr, u16::from(reg::GYRO_CONFIG0), &[0x06])
        .with_registers(addr, u16::from(reg::ACCEL_CONFIG0), &[0x06])
        .with_registers(addr, u16::from(reg::TEMP_DATA1), &[0u8; 14])
}

fn load_burst(bus: MockI2c, addr: u8, temp: i16, accel: [i16; 3], gyro: [i16; 3]) -> MockI2c {
    let mut bytes = [0u8; 14];
    bytes[0..2].copy_from_slice(&temp.to_be_bytes());
    bytes[2..4].copy_from_slice(&accel[0].to_be_bytes());
    bytes[4..6].copy_from_slice(&accel[1].to_be_bytes());
    bytes[6..8].copy_from_slice(&accel[2].to_be_bytes());
    bytes[8..10].copy_from_slice(&gyro[0].to_be_bytes());
    bytes[10..12].copy_from_slice(&gyro[1].to_be_bytes());
    bytes[12..14].copy_from_slice(&gyro[2].to_be_bytes());
    bus.with_registers(addr, u16::from(reg::TEMP_DATA1), &bytes)
}

#[test]
fn validates_address_constructors_and_accessors() {
    let bus = mock_icm42688(DEFAULT_ADDRESS);
    for bad in [0x00u8, 0x07, 0x78, 0xFF] {
        assert_eq!(
            Icm42688::new(bus.clone(), bad).unwrap_err(),
            Status::INVALID_ARGUMENT
        );
    }

    let dev_min = Icm42688::new(bus.clone(), 0x08).unwrap();
    assert_eq!(dev_min.address(), 0x08);
    assert_eq!(dev_min.config(), ImuConfig::default());

    let dev_high = Icm42688::new(bus.clone(), ADDR_HIGH).unwrap();
    assert_eq!(dev_high.address(), 0x69);

    let dev_max = Icm42688::new(bus.clone(), 0x77).unwrap();
    assert_eq!(dev_max.address(), 0x77);

    let mut dev = Icm42688::with_default_address(bus);
    assert_eq!(dev.address(), ADDR_LOW);
    assert_eq!(dev.address(), DEFAULT_ADDRESS);
    assert!(dev.bus().transfers().is_empty());
    assert!(dev.bus_mut().transfers().is_empty());
    let returned = dev.release();
    assert!(returned.transfers().is_empty());
}

#[test]
fn probe_rejects_wrong_who_am_i_and_init_aborts_before_writes() {
    let bus = mock_icm42688(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x42],
    );
    let mut dev = Icm42688::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::REG_BANK_SEL)),
        0x00
    );

    let cfg = ImuConfig {
        accel_range: AccelRange::G4,
        gyro_range: GyroRange::Dps500,
        accel_odr: Odr::Hz200,
        gyro_odr: Odr::Hz200,
    };
    assert_eq!(dev.init(cfg, &mut delay), Err(Status::NO_DEVICE));
    assert_eq!(delay.total_ns, 0);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::DEVICE_CONFIG)),
        0x00
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::PWR_MGMT0)),
        0x00
    );
    assert_eq!(dev.config(), ImuConfig::default());
}

#[test]
fn init_soft_reset_standby_and_data_ready_registers_and_delays() {
    let bus = mock_icm42688(ADDR_HIGH);
    let mut dev = Icm42688::new(bus.clone(), ADDR_HIGH).unwrap();
    let mut delay = MockDelay::new();

    // Standalone probe selects Bank 0 and verifies WHO_AM_I = 0x47.
    dev.probe().unwrap();
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::REG_BANK_SEL)), 0x00);

    // Standalone soft_reset writes DEVICE_CONFIG = 0x01 and delays 2 ms.
    dev.soft_reset(&mut delay).unwrap();
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::DEVICE_CONFIG)), 0x01);
    assert_eq!(delay.total_ns, 2_000_000);

    // Full init resets (2 ms), configures ranges/ODRs, powers LN 6-axis (0x0F), waits 1 ms.
    let mut init_delay = MockDelay::new();
    let cfg = ImuConfig {
        accel_range: AccelRange::G8,
        gyro_range: GyroRange::Dps250,
        accel_odr: Odr::Hz500,
        gyro_odr: Odr::Hz100,
    };
    dev.init(cfg, &mut init_delay).unwrap();
    assert_eq!(dev.config(), cfg);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::REG_BANK_SEL)), 0x00);
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::DEVICE_CONFIG)), 0x01);
    assert_eq!(
        bus.register(ADDR_HIGH, u16::from(reg::ACCEL_CONFIG0)),
        ((AccelRange::G8 as u8) << 5) | (Odr::Hz500 as u8)
    );
    assert_eq!(
        bus.register(ADDR_HIGH, u16::from(reg::GYRO_CONFIG0)),
        ((GyroRange::Dps250 as u8) << 5) | (Odr::Hz100 as u8)
    );
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::PWR_MGMT0)), 0x0F);
    assert_eq!(init_delay.total_ns, 3_000_000);
    assert_eq!(init_delay.calls, 2);

    // data_ready tests bit 3 (0x08) of INT_STATUS.
    assert_eq!(dev.data_ready(), Ok(true));
    let bus = bus.with_registers(ADDR_HIGH, u16::from(reg::INT_STATUS), &[0x07]);
    assert_eq!(dev.data_ready(), Ok(false));
    let bus = bus.with_registers(ADDR_HIGH, u16::from(reg::INT_STATUS), &[0xF8]);
    assert_eq!(dev.data_ready(), Ok(true));

    // set_standby clears PWR_MGMT0 to 0x00.
    dev.set_standby().unwrap();
    assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::PWR_MGMT0)), 0x00);
}

#[test]
fn burst_scaling_across_ranges_and_polymorphic_contracts() {
    let bus = load_burst(
        mock_icm42688(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        1_325,               // +35.00 °C (35_002 m°C)
        [2_048, -4_096, 0],  // at G16: +1000, -2000, 0 mg
        [16_384, -8_192, 0], // at Dps2000: +1_000_000, -500_000, 0 mdps
    );
    let mut dev = Icm42688::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(ImuConfig::default(), &mut delay).unwrap();

    assert_eq!(
        dev.read_raw(),
        Ok(RawSample {
            temp: 1_325,
            accel: [2_048, -4_096, 0],
            gyro: [16_384, -8_192, 0],
        })
    );

    let expected_default = ImuFixedSample {
        accel_mg: [1_000, -2_000, 0],
        gyro_mdps: [1_000_000, -500_000, 0],
        temp_c_x100: 3_500,
    };
    assert_eq!(dev.read_imu_fixed(), Ok(expected_default));
    assert_eq!(dev.read_temp_c_x100(), Ok(3_500));
    assert_eq!(dev.read_temp_mc(), Ok(35_002));

    // Polymorphic dispatch via &mut dyn Imu6Dof and &mut dyn TempSensor.
    {
        let imu: &mut dyn Imu6Dof = &mut dev;
        assert_eq!(imu.read_imu_fixed(), Ok(expected_default));
    }
    {
        let temp: &mut dyn TempSensor = &mut dev;
        assert_eq!(temp.read_temp_c_x100(), Ok(3_500));
        assert_eq!(temp.read_temp_c_x10(), Ok(350));
    }

    // Reconfigure to fine ranges (±2 g, ±15.625 dps) with negative temperature (-40.00 °C).
    let bus = load_burst(
        bus,
        DEFAULT_ADDRESS,
        -8_611,
        [16_384, -16_384, 8_192],
        [32_767, -32_768, 16_384],
    );
    let _ = bus;
    let fine_cfg = ImuConfig {
        accel_range: AccelRange::G2,
        gyro_range: GyroRange::Dps15_625,
        accel_odr: Odr::Hz50,
        gyro_odr: Odr::Hz50,
    };
    dev.init(fine_cfg, &mut delay).unwrap();
    assert_eq!(
        dev.read_imu_fixed(),
        Ok(ImuFixedSample {
            accel_mg: [1_000, -1_000, 500],
            gyro_mdps: [15_625, -15_625, 7_813],
            temp_c_x100: -4_000,
        })
    );
    assert_eq!(dev.read_temp_c_x100(), Ok(-4_000));
    assert_eq!(dev.read_temp_mc(), Ok(-39_998));
}

#[test]
fn propagates_bus_errors_and_recovers_cleanly() {
    let bus = load_burst(
        mock_icm42688(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        0,
        [2_048, 0, 0],
        [0, 0, 0],
    );
    let mut dev = Icm42688::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(ImuConfig::default(), &mut delay).unwrap();

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_imu_fixed(), Err(Status::IO));

    bus.fail_next(ErrorKind::Busy);
    assert_eq!(dev.read_temp_c_x100(), Err(Status::BUSY));

    bus.fail_next(ErrorKind::Failed);
    assert_eq!(dev.data_ready(), Err(Status::IO));

    // Failed init does not overwrite cached config.
    let other_cfg = ImuConfig {
        accel_range: AccelRange::G2,
        gyro_range: GyroRange::Dps125,
        accel_odr: Odr::Hz25,
        gyro_odr: Odr::Hz25,
    };
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.init(other_cfg, &mut delay), Err(Status::IO));
    assert_eq!(dev.config(), ImuConfig::default());

    // Subsequent calls succeed cleanly.
    assert_eq!(dev.data_ready(), Ok(true));
    assert_eq!(dev.read_temp_c_x100(), Ok(2_500));
    assert_eq!(
        dev.read_imu_fixed(),
        Ok(ImuFixedSample {
            accel_mg: [1_000, 0, 0],
            gyro_mdps: [0, 0, 0],
            temp_c_x100: 2_500,
        })
    );
}

#[test]
fn steady_state_operations_allocate_nothing() {
    let bus = load_burst(
        mock_icm42688(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        828,
        [2_048, -2_048, 0],
        [16_384, 0, -16_384],
    );
    let mut dev = Icm42688::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    // Warm up MockI2c register map entries, then disable transfer logging.
    dev.init(ImuConfig::default(), &mut delay).unwrap();
    dev.probe().unwrap();
    dev.soft_reset(&mut delay).unwrap();
    dev.data_ready().unwrap();
    dev.read_raw().unwrap();
    dev.read_imu_fixed().unwrap();
    dev.read_temp_c_x100().unwrap();
    dev.read_temp_mc().unwrap();
    dev.set_standby().unwrap();
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        assert!(dev.probe().is_ok());
        assert!(dev.soft_reset(&mut delay).is_ok());
        assert!(dev.init(ImuConfig::default(), &mut delay).is_ok());
        assert_eq!(dev.data_ready(), Ok(true));
        assert!(dev.read_raw().is_ok());
        assert!(dev.read_imu_fixed().is_ok());
        assert_eq!(dev.read_temp_c_x100(), Ok(3_125));
        assert_eq!(dev.read_temp_mc(), Ok(31_250));
        assert!(dev.set_standby().is_ok());
        {
            let imu: &mut dyn Imu6Dof = &mut dev;
            assert!(imu.read_imu_fixed().is_ok());
        }
        {
            let temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(temp.read_temp_c_x100(), Ok(3_125));
            assert_eq!(temp.read_temp_c_x10(), Ok(313));
        }
    });
    assert_eq!(allocs, 0);
}
