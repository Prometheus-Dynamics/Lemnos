#![cfg(feature = "async")]

use lemnos_driver_qmi8658::{
    AccelRange, DEFAULT_ADDRESS, GyroRange, ImuConfig, Odr, Qmi8658, Status, WHO_AM_I_ID, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn mock_qmi8658(addr: u8) -> MockI2c {
    MockI2c::new()
        .with_target(addr, AddressWidth::Bits8)
        .with_registers(addr, u16::from(reg::WHO_AM_I), &[WHO_AM_I_ID, 0x7C])
        .with_registers(addr, u16::from(reg::STATUS0), &[0x03])
        // +25.5 C = 25 * 256 + 128 = 6528 = 0x1980 (LE: [0x80, 0x19])
        .with_registers(addr, u16::from(reg::TEMP_L), &[0x80, 0x19])
        // Accel = [0, 0, 4096] (+1 g at ±8 g), Gyro = [64, -64, 0] (+1/-1 deg/s at ±512 dps)
        .with_registers(
            addr,
            u16::from(reg::AX_L),
            &[
                0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x40, 0x00, 0xC0, 0xFF, 0x00, 0x00,
            ],
        )
        .with_pending_polls(1)
}

#[test]
fn async_init_and_reads_match_sync_behavior() {
    let bus = mock_qmi8658(DEFAULT_ADDRESS);
    let cfg = ImuConfig::new(DEFAULT_ADDRESS)
        .with_accel(AccelRange::G8, Odr::Hz250)
        .with_gyro(GyroRange::Dps512, Odr::Hz250);
    let mut imu = Qmi8658::new(bus.clone(), cfg).unwrap();
    let mut delay = MockDelay::new();

    block_on(async {
        assert_eq!(imu.who_am_i_async().await.unwrap(), WHO_AM_I_ID);
        assert_eq!(imu.revision_id_async().await.unwrap(), 0x7C);
        imu.init_async(&mut delay).await.unwrap();

        let ready = imu.data_ready_async().await.unwrap();
        assert!(ready.accel && ready.gyro);

        let sample = imu.read_sample_async().await.unwrap();
        assert!((sample.accel.z - 9.806_65).abs() < 1e-4);
        assert!((sample.gyro.x - core::f32::consts::PI / 180.0).abs() < 1e-5);
        assert!((sample.gyro.y + core::f32::consts::PI / 180.0).abs() < 1e-5);

        let temp = imu.read_temperature_c_async().await.unwrap();
        assert!((temp - 25.5).abs() < 1e-3);

        let fixed = imu.read_fixed_async().await.unwrap();
        assert_eq!(fixed.accel_mg, [0, 0, 1_000]);
        assert_eq!(fixed.gyro_mdps, [1_000, -1_000, 0]);
        assert_eq!(fixed.temp_c_x10, 255);

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(imu.read_accel_async().await, Err(Status::BUSY));
        bus.fail_next(ErrorKind::Nack);
        assert_eq!(imu.read_gyro_async().await, Err(Status::IO));
    });

    assert_eq!(delay.total_ns, 15_000_000);
    assert_eq!(
        bus.register(DEFAULT_ADDRESS, u16::from(reg::CTRL7)),
        cfg.ctrl7()
    );
}

#[test]
fn async_steady_state_reads_allocate_nothing() {
    let bus = mock_qmi8658(DEFAULT_ADDRESS);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(imu.init_async(&mut delay)).unwrap();
    bus.set_logging(false);

    let (_, allocs) = allocations(|| {
        block_on(async {
            let _ = imu.data_ready_async().await.unwrap();
            let _ = imu.read_sample_async().await.unwrap();
            let _ = imu.read_fixed_async().await.unwrap();
            let _ = imu.read_accel_async().await.unwrap();
            let _ = imu.read_gyro_async().await.unwrap();
            let _ = imu.read_temperature_c_async().await.unwrap();
        });
    });
    assert_eq!(allocs, 0);
}

#[test]
fn generic_async_imu6dof_trait_reads_qmi8658_without_alloc() {
    use lemnos_driver_qmi8658::{AsyncImu6Dof, ImuFixedSample};

    async fn poll_generic_async<M: AsyncImu6Dof>(imu: &mut M) -> ImuFixedSample {
        imu.read_imu_fixed_async().await.unwrap()
    }

    let bus = mock_qmi8658(DEFAULT_ADDRESS);
    let mut imu = Qmi8658::new(bus.clone(), ImuConfig::default()).unwrap();
    let mut delay = MockDelay::new();
    block_on(async {
        imu.init_async(&mut delay).await.unwrap();
        let sample = poll_generic_async(&mut imu).await;
        assert_eq!(sample.temp_c_x100, 2550);
    });
    bus.set_logging(false);

    let (sample, allocs) = allocations(|| block_on(poll_generic_async(&mut imu)));
    assert_eq!(allocs, 0);
    assert_eq!(sample.temp_c_x100, 2550);
}
