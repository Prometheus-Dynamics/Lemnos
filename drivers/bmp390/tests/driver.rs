use lemnos_driver_bmp390::{
    ADDR_HIGH, BaroSample, Barometer, Bmp390, CHIP_ID_BMP388, CHIP_ID_BMP390, Calibration,
    ChipModel, DEFAULT_ADDRESS, IirFilter, Odr, Oversampling, PowerMode, RawData, SensorConfig,
    Status, TempSensor, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn sample_calib_bytes() -> [u8; 21] {
    let mut b = [0u8; 21];
    b[0..2].copy_from_slice(&27_648_u16.to_le_bytes()); // t1
    b[2..4].copy_from_slice(&19_200_u16.to_le_bytes()); // t2
    b[4] = (-7_i8) as u8; // t3
    b[5..7].copy_from_slice(&7_200_i16.to_le_bytes()); // p1
    b[7..9].copy_from_slice(&5_200_i16.to_le_bytes()); // p2
    b[9] = 6; // p3
    b[10] = 1; // p4
    b[11..13].copy_from_slice(&19_500_u16.to_le_bytes()); // p5
    b[13..15].copy_from_slice(&22_000_u16.to_le_bytes()); // p6
    b[15] = 3; // p7
    b[16] = (-5_i8) as u8; // p8
    b[17..19].copy_from_slice(&3_500_i16.to_le_bytes()); // p9
    b[19] = 6; // p10
    b[20] = (-11_i8) as u8; // p11
    b
}

fn sample_raw_bytes() -> [u8; 6] {
    let p: u32 = 6_550_000;
    let t: u32 = 8_400_000;
    [
        (p & 0xFF) as u8,
        ((p >> 8) & 0xFF) as u8,
        ((p >> 16) & 0xFF) as u8,
        (t & 0xFF) as u8,
        ((t >> 8) & 0xFF) as u8,
        ((t >> 16) & 0xFF) as u8,
    ]
}

fn mock_bmp390(chip_id: u8) -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[chip_id])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0x70])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::DATA_0), &sample_raw_bytes())
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CALIB_DATA),
            &sample_calib_bytes(),
        )
}

#[test]
fn validates_address_probes_both_models_and_rejects_uninitialized_reads() {
    let bus = MockI2c::new();
    assert_eq!(
        Bmp390::new(bus.clone(), 0x00).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert_eq!(
        Bmp390::new(bus.clone(), 0x78).unwrap_err(),
        Status::INVALID_ARGUMENT
    );
    assert!(Bmp390::new(bus, ADDR_HIGH).is_ok());

    let wrong = MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[0xFF]);
    let mut dev = Bmp390::with_default_address(wrong.clone());
    let mut delay = MockDelay::new();
    assert_eq!(dev.probe(), Err(Status::NO_DEVICE));
    assert_eq!(
        dev.init(SensorConfig::default(), &mut delay),
        Err(Status::NO_DEVICE)
    );
    assert_eq!(delay.total_ns, 0);
    assert_eq!(wrong.register(DEFAULT_ADDRESS, u16::from(reg::CMD)), 0);

    // BMP388 chip ID 0x50 is recognized too.
    let mut bmp388 = Bmp390::with_default_address(mock_bmp390(CHIP_ID_BMP388));
    assert_eq!(bmp388.probe(), Ok(ChipModel::Bmp388));
    assert_eq!(bmp388.read_baro_fixed(), Err(Status::FAILED_PRECONDITION));
    assert_eq!(bmp388.read_temp_c_x100(), Err(Status::FAILED_PRECONDITION));
}

#[test]
fn init_configures_registers_reads_compensated_sample_and_handles_errors() {
    let bus = mock_bmp390(CHIP_ID_BMP390);
    let mut dev = Bmp390::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let cfg = SensorConfig {
        press_osr: Oversampling::X16,
        temp_osr: Oversampling::X2,
        odr: Odr::Hz25,
        iir: IirFilter::Coeff7,
        mode: PowerMode::Normal,
    };

    assert_eq!(dev.init(cfg, &mut delay), Ok(ChipModel::Bmp390));
    assert_eq!(dev.model(), Some(ChipModel::Bmp390));
    assert_eq!(delay.total_ns, 2_000_000);
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::CMD)), 0xB6);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::OSR)),
        0x04 | (0x01 << 3)
    );
    assert_eq!(bus.register(DEFAULT_ADDRESS, u16::from(reg::ODR)), 0x03);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CONFIG)),
        0x03 << 1
    );
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::PWR_CTRL)),
        0x03 | (0x03 << 4)
    );

    let st = dev.read_status().unwrap();
    assert!(st.cmd_ready() && st.press_ready() && st.temp_ready());

    let expected = Calibration::from_bytes(sample_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));
    assert_eq!(dev.read_baro_fixed(), Ok(expected));
    assert_eq!(dev.read_temp_c_x100(), Ok(expected.temp_c_x100));

    dev.set_power_mode(PowerMode::Sleep).unwrap();
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::PWR_CTRL)),
        0x03
    );

    bus.fail_next(ErrorKind::Nack);
    assert_eq!(dev.read_baro_fixed(), Err(Status::IO));
    assert_eq!(dev.read_baro_fixed(), Ok(expected));
}

#[test]
fn polymorphic_barometer_and_temp_sensor_allocate_nothing() {
    fn poll_baro<B: Barometer>(b: &mut B) -> BaroSample {
        b.read_baro_fixed().unwrap()
    }
    fn poll_temp<T: TempSensor>(t: &mut T) -> (i16, i16) {
        (t.read_temp_c_x100().unwrap(), t.read_temp_c_x10().unwrap())
    }

    let bus = mock_bmp390(CHIP_ID_BMP390);
    let mut dev = Bmp390::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    dev.init(SensorConfig::default(), &mut delay).unwrap();

    let expected = Calibration::from_bytes(sample_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));
    assert_eq!(poll_baro(&mut dev), expected);
    assert_eq!(
        poll_temp(&mut dev),
        (expected.temp_c_x100, expected.temp_c_x10())
    );
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        {
            let dyn_baro: &mut dyn Barometer = &mut dev;
            assert_eq!(poll_baro(&mut { dyn_baro }), expected);
        }
        {
            let dyn_temp: &mut dyn TempSensor = &mut dev;
            assert_eq!(
                poll_temp(&mut { dyn_temp }),
                (expected.temp_c_x100, expected.temp_c_x10())
            );
        }
    });
    assert_eq!(
        allocs, 0,
        "polymorphic BMP390 Barometer/TempSensor allocated"
    );
}
