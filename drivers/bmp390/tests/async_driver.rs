#![cfg(feature = "async")]

use lemnos_driver_bmp390::{
    AsyncBarometer, AsyncTempSensor, BaroSample, Bmp390, CHIP_ID_BMP390, Calibration, ChipModel,
    DEFAULT_ADDRESS, PowerMode, RawData, SensorConfig, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn sample_calib_bytes() -> [u8; 21] {
    let mut b = [0u8; 21];
    b[0..2].copy_from_slice(&27_648_u16.to_le_bytes());
    b[2..4].copy_from_slice(&19_200_u16.to_le_bytes());
    b[4] = (-7_i8) as u8;
    b[5..7].copy_from_slice(&7_200_i16.to_le_bytes());
    b[7..9].copy_from_slice(&5_200_i16.to_le_bytes());
    b[9] = 6;
    b[10] = 1;
    b[11..13].copy_from_slice(&19_500_u16.to_le_bytes());
    b[13..15].copy_from_slice(&22_000_u16.to_le_bytes());
    b[15] = 3;
    b[16] = (-5_i8) as u8;
    b[17..19].copy_from_slice(&3_500_i16.to_le_bytes());
    b[19] = 6;
    b[20] = (-11_i8) as u8;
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

fn mock_bmp390() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[CHIP_ID_BMP390])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::STATUS), &[0x70])
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::DATA_0), &sample_raw_bytes())
        .with_registers(
            DEFAULT_ADDRESS,
            u16::from(reg::CALIB_DATA),
            &sample_calib_bytes(),
        )
        .with_pending_polls(1)
}

#[test]
fn async_polymorphic_barometer_and_temp_sensor_allocate_nothing() {
    async fn poll_baro_async<B: AsyncBarometer>(b: &mut B) -> BaroSample {
        b.read_baro_fixed_async().await.unwrap()
    }
    async fn poll_temp_async<T: AsyncTempSensor>(t: &mut T) -> (i16, i16) {
        (
            t.read_temp_c_x100_async().await.unwrap(),
            t.read_temp_c_x10_async().await.unwrap(),
        )
    }

    let bus = mock_bmp390();
    let mut dev = Bmp390::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let expected = Calibration::from_bytes(sample_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));

    block_on(async {
        assert_eq!(
            dev.init_async(SensorConfig::default(), &mut delay).await,
            Ok(ChipModel::Bmp390)
        );
        assert_eq!(poll_baro_async(&mut dev).await, expected);
        assert_eq!(
            poll_temp_async(&mut dev).await,
            (expected.temp_c_x100, expected.temp_c_x10())
        );
        dev.set_power_mode_async(PowerMode::Forced).await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_baro_fixed_async().await, Err(Status::BUSY));
    });
    assert_eq!(delay.total_ns, 2_000_000);

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            assert_eq!(poll_baro_async(&mut dev).await, expected);
            assert_eq!(
                poll_temp_async(&mut dev).await,
                (expected.temp_c_x100, expected.temp_c_x10())
            );
        });
    });
    assert_eq!(allocs, 0, "async BMP390 Barometer/TempSensor allocated");
}
