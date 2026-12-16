#![cfg(feature = "async")]

use lemnos_driver_bme280::{
    AsyncBarometer, AsyncHumiditySensor, AsyncTempSensor, BaroSample, Bme280, CHIP_ID, Calibration,
    DEFAULT_ADDRESS, HumiditySample, RawData, SensorConfig, SensorMode, Status, reg,
};
use lemnos_hal::ErrorKind;
use lemnos_hal::mock::{MockDelay, MockI2c, MockOp, block_on};
use lemnos_hal::register::AddressWidth;
use lemnos_measure::test_alloc::{Counting, allocations};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn sample_tp_calib_bytes() -> [u8; 26] {
    let mut b = [0u8; 26];
    b[0..2].copy_from_slice(&27_504_u16.to_le_bytes());
    b[2..4].copy_from_slice(&26_435_i16.to_le_bytes());
    b[4..6].copy_from_slice(&(-1_000_i16).to_le_bytes());
    b[6..8].copy_from_slice(&36_477_u16.to_le_bytes());
    b[8..10].copy_from_slice(&(-10_685_i16).to_le_bytes());
    b[10..12].copy_from_slice(&3_024_i16.to_le_bytes());
    b[12..14].copy_from_slice(&2_855_i16.to_le_bytes());
    b[14..16].copy_from_slice(&140_i16.to_le_bytes());
    b[16..18].copy_from_slice(&(-7_i16).to_le_bytes());
    b[18..20].copy_from_slice(&15_500_i16.to_le_bytes());
    b[20..22].copy_from_slice(&(-14_600_i16).to_le_bytes());
    b[22..24].copy_from_slice(&6_000_i16.to_le_bytes());
    b[24] = 0x00;
    b[25] = 75;
    b
}

fn sample_h_calib_bytes() -> [u8; 7] {
    let h4_raw: u16 = 334 & 0x0FFF;
    let h5_raw: u16 = 50 & 0x0FFF;
    let mut b = [0u8; 7];
    b[0..2].copy_from_slice(&370_i16.to_le_bytes());
    b[2] = 0;
    b[3] = (h4_raw >> 4) as u8;
    b[4] = ((h4_raw & 0x0F) as u8) | (((h5_raw & 0x0F) as u8) << 4);
    b[5] = (h5_raw >> 4) as u8;
    b[6] = 30;
    b
}

fn sample_raw_bytes() -> [u8; 8] {
    [0x65, 0x5A, 0xC0, 0x7E, 0xED, 0x00, 0x73, 0x3C]
}

fn mock_bme280() -> MockI2c {
    MockI2c::new()
        .with_target(DEFAULT_ADDRESS, AddressWidth::Bits8)
        .with_registers(DEFAULT_ADDRESS, u16::from(reg::CHIP_ID), &[CHIP_ID])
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
        .with_pending_polls(1)
}

#[test]
fn async_all_three_contracts_init_order_recovery_and_zero_alloc() {
    async fn poll_temp_async<T: AsyncTempSensor>(t: &mut T) -> (i16, i16) {
        (
            t.read_temp_c_x100_async().await.unwrap(),
            t.read_temp_c_x10_async().await.unwrap(),
        )
    }
    async fn poll_hum_async<H: AsyncHumiditySensor>(h: &mut H) -> HumiditySample {
        h.read_humidity_fixed_async().await.unwrap()
    }
    async fn poll_baro_async<B: AsyncBarometer>(b: &mut B) -> BaroSample {
        b.read_baro_fixed_async().await.unwrap()
    }

    let bus = mock_bme280();
    let mut dev = Bme280::with_default_address(bus.clone());
    let mut delay = MockDelay::new();
    let expected = Calibration::from_bytes(sample_tp_calib_bytes(), sample_h_calib_bytes())
        .compensate_sample(RawData::from_bytes(sample_raw_bytes()));
    let exp_baro = expected.to_baro();
    let exp_hum = expected.to_humidity();

    block_on(async {
        assert_eq!(
            dev.read_env_sample_async().await,
            Err(Status::FAILED_PRECONDITION)
        );
        dev.init_async(SensorConfig::default(), &mut delay)
            .await
            .unwrap();
        assert_eq!(dev.is_measuring_async().await, Ok(true));
        assert_eq!(
            poll_temp_async(&mut dev).await,
            (expected.temp_c_x100, exp_baro.temp_c_x10())
        );
        assert_eq!(poll_hum_async(&mut dev).await, exp_hum);
        assert_eq!(poll_baro_async(&mut dev).await, exp_baro);

        dev.set_mode_async(SensorMode::Forced).await.unwrap();

        bus.fail_next(ErrorKind::Busy);
        assert_eq!(dev.read_env_sample_async().await, Err(Status::BUSY));
        assert_eq!(dev.read_env_sample_async().await, Ok(expected));
    });
    assert_eq!(delay.total_ns, 3_000_000);

    // Verify CTRL_HUM was written before CTRL_MEAS during init_async.
    let write_regs: Vec<u8> = bus
        .transfers()
        .into_iter()
        .filter_map(|t| match t.ops.as_slice() {
            [MockOp::Write(bytes)] if bytes.len() == 2 => Some(bytes[0]),
            _ => None,
        })
        .collect();
    assert_eq!(
        &write_regs[..4],
        &[reg::RESET, reg::CTRL_HUM, reg::CONFIG, reg::CTRL_MEAS]
    );

    bus.set_logging(false);
    let (_, allocs) = allocations(|| {
        block_on(async {
            assert_eq!(
                poll_temp_async(&mut dev).await,
                (expected.temp_c_x100, exp_baro.temp_c_x10())
            );
            assert_eq!(poll_hum_async(&mut dev).await, exp_hum);
            assert_eq!(poll_baro_async(&mut dev).await, exp_baro);
        });
    });
    assert_eq!(
        allocs, 0,
        "async BME280 TempSensor/HumiditySensor/Barometer allocated"
    );
}
