use lemnos_contract_accelerometer::Accelerometer;
use lemnos_contract_gyroscope::Gyroscope;
use lemnos_driver_bmi088::chip::{
    ACC_TEMP_MSB, AccelRange, AccelRate, Bmi088I2c, DEFAULT_ACCEL_ADDRESS, DEFAULT_GYRO_ADDRESS,
    Failure, FixedSample, GyroRange, GyroRate, ImuConfig, decode_temp_c_x10,
};
use lemnos_hal::mock::{MockDelay, MockI2c};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_bmi088() -> MockI2c {
    // Accel ±6g: 5461 counts ~= +1.000 g (+1000 mg)
    let mut acc_data = [0u8; 6];
    acc_data[4..6].copy_from_slice(&5461_i16.to_le_bytes());

    // Temp = +25.0 C -> delta = +2.0 C -> +16 LSB (16 << 5 = 0x0200 -> MSB=0x02, LSB=0x00)
    let temp_bytes = [0x02u8, 0x00u8];

    // Gyro ±2000dps: 16384 counts = +1000.000 dps (+1_000_000 mdps), -8192 = -500_000 mdps
    let mut gyr_data = [0u8; 6];
    gyr_data[0..2].copy_from_slice(&16384_i16.to_le_bytes());
    gyr_data[2..4].copy_from_slice(&(-8192_i16).to_le_bytes());

    MockI2c::new()
        .with_target(DEFAULT_ACCEL_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ACCEL_ADDRESS, 0x00, &[0x1E])
        .with_registers(DEFAULT_ACCEL_ADDRESS, 0x12, &acc_data)
        .with_registers(DEFAULT_ACCEL_ADDRESS, ACC_TEMP_MSB, &temp_bytes)
        .with_target(DEFAULT_GYRO_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_GYRO_ADDRESS, 0x00, &[0x0F])
        .with_registers(DEFAULT_GYRO_ADDRESS, 0x02, &gyr_data)
}

#[test]
fn standalone_mcu_core_init_fixed_temp_and_contracts() {
    // Temperature decoder checks (Bosch datasheet 5.3.7: T = raw_i11 * 0.125 + 23.0).
    assert_eq!(decode_temp_c_x10(0x00, 0x00), 230); // +23.0 C
    assert_eq!(decode_temp_c_x10(0x02, 0x00), 250); // +25.0 C (+16 LSB)
    assert_eq!(decode_temp_c_x10(0xFF, 0x00), 220); // +22.0 C (-8 LSB = 0x7F8 -> msb 0xFF, lsb 0x00)

    let bus = mock_bmi088();
    let cfg = ImuConfig {
        accel_address: DEFAULT_ACCEL_ADDRESS,
        gyro_address: DEFAULT_GYRO_ADDRESS,
        accel_range: AccelRange::G6,
        accel_rate: AccelRate::Hz200,
        gyro_range: GyroRange::Dps2000,
        gyro_rate: GyroRate::Hz1000,
    };
    let mut imu = Bmi088I2c::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();
    imu.init(&mut delay).unwrap();
    // 1 ms (acc reset) + 1 ms (suspend) + 5 ms (pwr on) + 30 ms (gyro reset) = 37 ms
    assert_eq!(delay.total_ns, 37_000_000);
    assert_eq!(
        bus.register(DEFAULT_ACCEL_ADDRESS, 0x41),
        AccelRange::G6 as u8
    );
    assert_eq!(
        bus.register(DEFAULT_ACCEL_ADDRESS, 0x40),
        AccelRate::Hz200 as u8
    );
    assert_eq!(
        bus.register(DEFAULT_GYRO_ADDRESS, 0x0F),
        GyroRange::Dps2000 as u8
    );
    assert_eq!(
        bus.register(DEFAULT_GYRO_ADDRESS, 0x10),
        GyroRate::Hz1000 as u8
    );

    assert_eq!(
        imu.read_fixed().unwrap(),
        FixedSample {
            accel_mg: [0, 0, 1_000],
            gyro_mdps: [1_000_000, -500_000, 0],
            temp_c_x10: 250,
        }
    );

    let a = Accelerometer::read(&mut imu).unwrap();
    assert!((a.z - 9.806_65).abs() < 0.01);
    let g = Gyroscope::read(&mut imu).unwrap();
    assert!((g.x - (1000.0 * core::f32::consts::PI / 180.0)).abs() < 0.01);

    // Wrong chip ID fails cleanly.
    let bad_bus = MockI2c::new()
        .with_target(DEFAULT_ACCEL_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ACCEL_ADDRESS, 0x00, &[0x99]);
    let mut bad = Bmi088I2c::new(bad_bus, ImuConfig::default()).unwrap();
    assert_eq!(bad.init(&mut delay), Err(Failure::WrongChip));
}

#[test]
fn standalone_mcu_steady_state_reads_allocate_nothing() {
    let bus = mock_bmi088();
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    imu.init(&mut delay).unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        let _ = imu.read_fixed().unwrap();
        let _ = Accelerometer::read(&mut imu).unwrap();
        let _ = Gyroscope::read(&mut imu).unwrap();
    });
    assert_eq!(allocs, 0);
}

#[cfg(feature = "async")]
#[test]
fn standalone_mcu_async_core_works_and_allocates_nothing() {
    use lemnos_hal::mock::block_on;

    let bus = mock_bmi088().with_pending_polls(1);
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        imu.init_async(&mut delay).await.unwrap();
        let fixed = imu.read_fixed_async().await.unwrap();
        assert_eq!(fixed.accel_mg, [0, 0, 1_000]);
        assert_eq!(fixed.gyro_mdps, [1_000_000, -500_000, 0]);
        assert_eq!(fixed.temp_c_x10, 250);
    });

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = imu.read_fixed_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_imu6dof_trait_reads_bmi088_without_alloc() {
    use lemnos_driver_bmi088::chip::{Imu6Dof, ImuFixedSample};

    fn poll_generic<M: Imu6Dof>(imu: &mut M) -> ImuFixedSample {
        imu.read_imu_fixed().unwrap()
    }

    let bus = mock_bmi088();
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    imu.init(&mut delay).unwrap();
    let expected = ImuFixedSample {
        accel_mg: [0, 0, 1_000],
        gyro_mdps: [1_000_000, -500_000, 0],
        temp_c_x100: 2500,
    };
    assert_eq!(poll_generic(&mut imu), expected);
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| poll_generic(&mut imu));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

#[cfg(feature = "async")]
#[test]
fn generic_async_imu6dof_trait_reads_bmi088_without_alloc() {
    use lemnos_driver_bmi088::chip::{AsyncImu6Dof, ImuFixedSample};
    use lemnos_hal::mock::block_on;

    async fn poll_generic_async<M: AsyncImu6Dof>(imu: &mut M) -> ImuFixedSample {
        imu.read_imu_fixed_async().await.unwrap()
    }

    let bus = mock_bmi088().with_pending_polls(1);
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    let expected = ImuFixedSample {
        accel_mg: [0, 0, 1_000],
        gyro_mdps: [1_000_000, -500_000, 0],
        temp_c_x100: 2500,
    };
    block_on(async {
        imu.init_async(&mut delay).await.unwrap();
        assert_eq!(poll_generic_async(&mut imu).await, expected);
    });
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| block_on(poll_generic_async(&mut imu)));
    assert_eq!(allocs, 0);
    assert_eq!(sample, expected);
}

#[test]
fn generic_temp_sensor_trait_reads_bmi088_without_alloc() {
    use lemnos_driver_bmi088::chip::TempSensor;

    fn read_generic<T: TempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100().unwrap(),
            sensor.read_temp_c_x10().unwrap(),
        )
    }

    let bus = mock_bmi088();
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    imu.init(&mut delay).unwrap();
    assert_eq!(read_generic(&mut imu), (2500, 250));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| {
        let dyn_sensor: &mut dyn TempSensor = &mut imu;
        read_generic(&mut { dyn_sensor })
    });
    assert_eq!(allocs, 0);
    assert_eq!(got, (2500, 250));
}

#[cfg(feature = "async")]
#[test]
fn generic_async_temp_sensor_reads_bmi088_without_alloc() {
    use lemnos_driver_bmi088::chip::AsyncTempSensor;
    use lemnos_hal::mock::block_on;

    async fn read_generic_async<T: AsyncTempSensor>(sensor: &mut T) -> (i16, i16) {
        (
            sensor.read_temp_c_x100_async().await.unwrap(),
            sensor.read_temp_c_x10_async().await.unwrap(),
        )
    }

    let bus = mock_bmi088().with_pending_polls(1);
    let mut imu = Bmi088I2c::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(imu.init_async(&mut delay)).unwrap();
    assert_eq!(block_on(read_generic_async(&mut imu)), (2500, 250));
    bus.set_logging(false);

    let (got, allocs) = allocations(|| block_on(read_generic_async(&mut imu)));
    assert_eq!(allocs, 0);
    assert_eq!(got, (2500, 250));
}
