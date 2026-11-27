#![cfg(feature = "async")]

use lemnos_driver_icm42688::{
    ADDR_HIGH, AccelRange, AsyncImu6Dof, AsyncTempSensor, DEFAULT_ADDRESS, GyroRange, Icm42688,
    ImuConfig, ImuFixedSample, Odr, RawSample, Status, WHO_AM_I_VALUE, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_async_icm42688(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_pending_polls(1)
        .with_registers(addr, u16::from(reg::WHO_AM_I), &[WHO_AM_I_VALUE])
        .with_registers(addr, u16::from(reg::REG_BANK_SEL), &[0x02])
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

async fn read_imu_generic<M: AsyncImu6Dof>(imu: &mut M) -> ImuFixedSample {
    imu.read_imu_fixed_async().await.unwrap()
}

async fn read_temp_generic<T: AsyncTempSensor>(temp: &mut T) -> (i16, i16) {
    let x100 = temp.read_temp_c_x100_async().await.unwrap();
    let x10 = temp.read_temp_c_x10_async().await.unwrap();
    (x100, x10)
}

#[test]
fn async_probe_init_reads_contracts_and_error_recovery() {
    // Wrong WHO_AM_I fails probe_async and init_async without resetting or delaying.
    let bad_bus = mock_async_icm42688(DEFAULT_ADDRESS).with_registers(
        DEFAULT_ADDRESS,
        u16::from(reg::WHO_AM_I),
        &[0x00],
    );
    let mut bad_dev = Icm42688::with_default_address(bad_bus.clone());
    let mut bad_delay = MockDelay::new();
    block_on(async {
        assert_eq!(bad_dev.probe_async().await, Err(Status::NO_DEVICE));
        assert_eq!(
            bad_dev
                .init_async(ImuConfig::default(), &mut bad_delay)
                .await,
            Err(Status::NO_DEVICE)
        );
    });
    assert_eq!(bad_delay.total_ns, 0);
    assert_eq!(
        bad_bus.register(DEFAULT_ADDRESS, u16::from(reg::PWR_MGMT0)),
        0x00
    );

    // Valid async initialization, burst reads, contracts, standby, and error recovery.
    let bus = load_burst(
        mock_async_icm42688(ADDR_HIGH),
        ADDR_HIGH,
        828,                      // +31.25 °C (31_250 m°C)
        [8_192, -4_096, 0],       // at G4: +1000, -500, 0 mg
        [16_384, -16_384, 8_192], // at Dps500: +250_000, -250_000, +125_000 mdps
    );
    let mut dev = Icm42688::new(bus.clone(), ADDR_HIGH).unwrap();
    let mut delay = MockDelay::new();
    let cfg = ImuConfig {
        accel_range: AccelRange::G4,
        gyro_range: GyroRange::Dps500,
        accel_odr: Odr::Hz200,
        gyro_odr: Odr::Hz500,
    };

    let expected = ImuFixedSample {
        accel_mg: [1_000, -500, 0],
        gyro_mdps: [250_000, -250_000, 125_000],
        temp_c_x100: 3_125,
    };

    block_on(async {
        dev.init_async(cfg, &mut delay).await.unwrap();
        assert_eq!(dev.config(), cfg);
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::REG_BANK_SEL)), 0x00);
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::DEVICE_CONFIG)), 0x01);
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::ACCEL_CONFIG0)),
            cfg.accel_config0()
        );
        assert_eq!(
            bus.register(ADDR_HIGH, u16::from(reg::GYRO_CONFIG0)),
            cfg.gyro_config0()
        );
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::PWR_MGMT0)), 0x0F);

        assert_eq!(dev.data_ready_async().await, Ok(true));
        assert_eq!(
            dev.read_raw_async().await,
            Ok(RawSample {
                temp: 828,
                accel: [8_192, -4_096, 0],
                gyro: [16_384, -16_384, 8_192],
            })
        );
        assert_eq!(dev.read_imu_fixed_async().await, Ok(expected));
        assert_eq!(read_imu_generic(&mut dev).await, expected);
        assert_eq!(dev.read_temp_c_x100_async().await, Ok(3_125));
        assert_eq!(dev.read_temp_mc_async().await, Ok(31_250));
        assert_eq!(read_temp_generic(&mut dev).await, (3_125, 313));

        dev.set_standby_async().await.unwrap();
        assert_eq!(bus.register(ADDR_HIGH, u16::from(reg::PWR_MGMT0)), 0x00);

        // Bus error propagation and recovery.
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(dev.read_imu_fixed_async().await, Err(Status::IO));
        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_temp_mc_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_temp_mc_async().await, Ok(31_250));
    });

    assert_eq!(delay.total_ns, 3_000_000);
    assert_eq!(delay.calls, 2);
}

#[test]
fn async_steady_state_allocates_nothing() {
    let bus = load_burst(
        mock_async_icm42688(DEFAULT_ADDRESS),
        DEFAULT_ADDRESS,
        -3_312,
        [2_048, 0, -2_048],
        [0, 16_384, 0],
    );
    let mut dev = Icm42688::with_default_address(bus.clone());
    let mut delay = MockDelay::new();

    block_on(async {
        dev.init_async(ImuConfig::default(), &mut delay)
            .await
            .unwrap();
        dev.probe_async().await.unwrap();
        dev.soft_reset_async(&mut delay).await.unwrap();
        dev.data_ready_async().await.unwrap();
        dev.read_raw_async().await.unwrap();
        dev.read_imu_fixed_async().await.unwrap();
        dev.read_temp_c_x100_async().await.unwrap();
        dev.read_temp_mc_async().await.unwrap();
        dev.set_standby_async().await.unwrap();
    });
    bus.set_logging(false);

    let ((), allocs) = allocations(|| {
        block_on(async {
            assert!(dev.probe_async().await.is_ok());
            assert!(dev.soft_reset_async(&mut delay).await.is_ok());
            assert!(
                dev.init_async(ImuConfig::default(), &mut delay)
                    .await
                    .is_ok()
            );
            assert_eq!(dev.data_ready_async().await, Ok(true));
            assert!(dev.read_raw_async().await.is_ok());
            assert!(dev.read_imu_fixed_async().await.is_ok());
            assert!(AsyncImu6Dof::read_imu_fixed_async(&mut dev).await.is_ok());
            assert_eq!(dev.read_temp_c_x100_async().await, Ok(0));
            assert_eq!(dev.read_temp_mc_async().await, Ok(0));
            assert_eq!(
                AsyncTempSensor::read_temp_c_x100_async(&mut dev).await,
                Ok(0)
            );
            assert_eq!(
                AsyncTempSensor::read_temp_c_x10_async(&mut dev).await,
                Ok(0)
            );
            assert!(dev.set_standby_async().await.is_ok());
        });
    });
    assert_eq!(allocs, 0);
}
