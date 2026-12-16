use lemnos_driver_bme280::{
    ADDR_HIGH, BaroSample, Barometer, Bme280, CHIP_ID, Calibration, DEFAULT_ADDRESS,
    HumiditySample, HumiditySensor, IirFilter, Oversampling, RawData, SOFT_RESET_CMD, SensorConfig,
    SensorMode, StandbyTime, Status, TempSensor, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, MockOp};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn sample_tp_calib_bytes() -> [u8; 26] {
    let mut b = [0u8; 26];
    b[0..2].copy_from_slice(&27_504_u16.to_le_bytes()); // dig_t1
    b[2..4].copy_from_slice(&26_435_i16.to_le_bytes()); // dig_t2
    b[4..6].copy_from_slice(&(-1_000_i16).to_le_bytes()); // dig_t3
    b[6..8].copy_from_slice(&36_477_u16.to_le_bytes()); // dig_p1
    b[8..10].copy_from_slice(&(-10_685_i16).to_le_bytes()); // dig_p2
    b[10..12].copy_from_slice(&3_024_i16.to_le_bytes()); // dig_p3
    b[12..14].copy_from_slice(&2_855_i16.to_le_bytes()); // dig_p4
    b[14..16].copy_from_slice(&140_i16.to_le_bytes()); // dig_p5
    b[16..18].copy_from_slice(&(-7_i16).to_le_bytes()); // dig_p6
    b[18..20].copy_from_slice(&15_500_i16.to_le_bytes()); // dig_p7
    b[20..22].copy_from_slice(&(-14_600_i16).to_le_bytes()); // dig_p8
    b[22..24].copy_from_slice(&6_000_i16.to_le_bytes()); // dig_p9
    b[24] = 0x00; // reserved 0xA0
    b[25] = 75; // dig_h1
    b
}

fn sample_h_calib_bytes() -> [u8; 7] {
    let h4_raw: u16 = 334 & 0x0FFF;
    let h5_raw: u16 = 50 & 0x0FFF;
    let mut b = [0u8; 7];
    b[0..2].copy_from_slice(&370_i16.to_le_bytes()); // dig_h2
    b[2] = 0; // dig_h3
    b[3] = (h4_raw >> 4) as u8; // 0xE4
    b[4] = ((h4_raw & 0x0F) as u8) | (((h5_raw & 0x0F) as u8) << 4); // 0xE5
    b[5] = (h5_raw >> 4) as u8; // 0xE6
    b[6] = 30; // dig_h6
    b
}

fn sample_raw_bytes() -> [u8; 8] {
    // press = 415148 (0x655AC), temp = 519888 (0x7EED0), hum = 29500 (0x733C)
    [0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0x73, 0x3C]
}

fn mock_bme280(chip_id: u8) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[chip_id])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0x08])
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CALIB_TP_START),
            &sample_tp_calib_bytes(),
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CALIB_H_START),
            &sample_h_calib_bytes(),
        )
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::PRESS_MSB),
            &sample_raw_bytes(),
        )
}

#[test]
fn validates_address_probes_and_rejects_uninitialized_reads() {
    let bus = MockI2c::new();
    assert_eq!(
        Bme280::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Bme280::new(bus.clone(), 0x07).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Bme280::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    let high = Bme280::new(bus, ADDR_HIGH).unwrap();
    assert_eq!(high.address(), ADDR_HIGH);
    assert_eq!(high.calibration(), None);

    // Wrong CHIP_ID must fail probe and init without writing RESET or delaying.
    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[0x58]);
    let mut dev = Bme280::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        dev.init(SensorConfig::default(), &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, u16::from(reg::RESET)), 0);

    // Valid chip but uninitialized must reject compensated reads across all 3 contracts.
    let mut uninit = Bme280::with_default_address(mock_bme280(CHIP_ID));
    assert_eq!(uninit.probe(), Ok(()));
    assert_eq!(uninit.read_env_sample(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(uninit.read_temp_c_x100(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(
        uninit.read_humidity_fixed(),
        Err(Status::FAILED_PRECONDITION)
    );
    assert_eq!(uninit.read_baro_fixed(), Err(Status::FAILED_PRECONDITION));
}

#[test]
fn init_writes_ctrl_hum_before_ctrl_meas_reads_samples_and_recovers_from_errors() {
    let bus = mock_bme280(CHIP_ID);
    let mut dev = Bme280::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let cfg = SensorConfig {
        temp_os: Oversampling::X2,
        press_os: Oversampling::X16,
        hum_os: Oversampling::X4,
        mode: SensorMode::Normal,
        standby: StandbyTime::Ms250,
        filter: IirFilter::X8,
    };

    dev.init(cfg, &mut delay).unwrap();
    assert_eq!(delay.total_ns, 3_000_000);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::RESET)),
        SOFT_RESET_CMD
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_HUM)),
        cfg.ctrl_hum_byte()
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG)),
        cfg.config_byte()
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_MEAS)),
        cfg.ctrl_meas_byte()
    );

    // Verify exact write ordering: RESET, then CTRL_HUM strictly before CTRL_MEAS (DS002 5.4.3).
    let write_regs: Vec<u8> = bus
        .transfers()
        .into_iter()
        .filter_map(|t| match t.ops.as_slice() {
            [MockOp::Write(bytes)] if bytes.len() == 2 => Some(bytes[0]),
            _ => None,
        })
        .collect();
    assert_eq!(
        write_regs,
        vec![reg::RESET, reg::CTRL_HUM, reg::CONFIG, reg::CTRL_MEAS]
    );

    assert_eq!(dev.is_measuring(), Ok(true));
    bus.clone()
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0x00]);
    assert_eq!(dev.is_measuring(), Ok(false));

    let expected = Calibration::from_bytes(sample_tp_calib_bytes(), sample_h_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));
    assert_eq!(dev.read_env_sample(), Ok(expected));
    assert_eq!(dev.read_temp_c_x100(), Ok(expected.temp_c_x100));
    assert_eq!(dev.read_humidity_fixed(), Ok(expected.to_humidity()));
    assert_eq!(dev.read_baro_fixed(), Ok(expected.to_baro()));

    dev.set_mode(SensorMode::Sleep).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL_MEAS)),
        ((Oversampling::X2 as u8) << 5) | ((Oversampling::X16 as u8) << 2)
    );

    // Transient bus NACK maps to Status::IO and recovers cleanly on the next read.
    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_env_sample(), Err(Status::IO));
    assert_eq!(dev.read_env_sample(), Ok(expected));
}

#[test]
fn polymorphic_temp_humidity_barometer_allocate_nothing() {
    fn poll_temp<T: TempSensor>(t: &mut T) -> (i16, i16) {
        (t.read_temp_c_x100().unwrap(), t.read_temp_c_x10().unwrap())
    }
    fn poll_hum<H: HumiditySensor>(h: &mut H) -> HumiditySample {
        h.read_humidity_fixed().unwrap()
    }
    fn poll_baro<B: Barometer>(b: &mut B) -> BaroSample {
        b.read_baro_fixed().unwrap()
    }

    let bus = mock_bme280(CHIP_ID);
    let mut dev = Bme280::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(SensorConfig::default(), &mut delay).unwrap();

    let expected = Calibration::from_bytes(sample_tp_calib_bytes(), sample_h_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));
    let exp_baro = expected.to_baro();
    let exp_hum = expected.to_humidity();

    assert_eq!(
        poll_temp(&mut dev),
        (expected.temp_c_x100, exp_baro.temp_c_x10())
    );
    assert_eq!(poll_hum(&mut dev), exp_hum);
    assert_eq!(poll_baro(&mut dev), exp_baro);

    bus.set_logging(false);
    let ((), allocs) = allocations(|| {
        {
            let dyn_temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(
                poll_temp(&mut { dyn_temp }),
                (expected.temp_c_x100, exp_baro.temp_c_x10())
            );
        }
        {
            let dyn_hum: &mut dyn HumiditySensor = &mut dev;
            assert_eq!(poll_hum(&mut { dyn_hum }), exp_hum);
        }
        {
            let dyn_baro: &mut dyn Barometer = &mut dev;
            assert_eq!(poll_baro(&mut { dyn_baro }), exp_baro);
        }
    });
    assert_eq!(
        allocs, 0,
        "polymorphic BME280 TempSensor/HumiditySensor/Barometer allocated"
    );
}
